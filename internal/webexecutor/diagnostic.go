package webexecutor

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"sync"

	"github.com/google/uuid"
)

type webDiagnostic struct {
	SchemaVersion int     `json:"schemaVersion"`
	UnixMS        int64   `json:"unixMs"`
	Stage         string  `json:"stage"`
	Event         string  `json:"event"`
	HTTPStatus    *int    `json:"httpStatus"`
	Field         string  `json:"field,omitempty"`
	SafeFailure   *string `json:"safeFailure"`
}

// Only the existing adapter's typed web observations cross the stderr boundary.
// Do not forward raw worker output, provider bodies, URLs, headers or credentials.
type diagnosticWriter struct {
	mu        sync.Mutex
	operation string
	target    io.Writer
	line      []byte
	dropped   bool
	count     int
	billable  *bool
}

func newDiagnosticWriter(operation string, target io.Writer) io.Writer {
	id, err := uuid.Parse(operation)
	if err != nil || id.Version() != 7 || id.String() != operation {
		return io.Discard
	}
	return &diagnosticWriter{operation: operation, target: target}
}

func (w *diagnosticWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	for _, b := range p {
		if b == '\n' {
			if !w.dropped && w.count < 8 {
				w.emit()
			}
			w.line, w.dropped = w.line[:0], false
		} else if len(w.line) < 512 && !w.dropped {
			w.line = append(w.line, b)
		} else {
			w.dropped = true
		}
	}
	return len(p), nil
}

func (w *diagnosticWriter) emit() {
	var record webDiagnostic
	decoder := json.NewDecoder(bytes.NewReader(w.line))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&record) != nil || record.SchemaVersion != 1 || record.UnixMS <= 0 || record.SafeFailure != nil {
		return
	}
	if decoder.Decode(new(any)) != io.EOF {
		return
	}
	if record.Stage == "web_usage" && record.HTTPStatus == nil && record.Field == "" && (record.Event == "billable" || record.Event == "free") {
		value := record.Event == "billable"
		w.billable = &value
		return
	}
	valid := false
	switch record.Stage {
	case "web_http_send":
		valid = record.Event == "request" && record.HTTPStatus == nil
	case "web_http_response":
		valid = record.Event == "response" && record.HTTPStatus != nil && *record.HTTPStatus >= 100 && *record.HTTPStatus <= 599
		valid = valid || ((record.Event == "expired" || record.Event == "transport_unavailable") && record.HTTPStatus == nil)
	case "web_normalize":
		switch record.Field {
		case "":
			valid = (record.Event == "succeeded" || record.Event == "url_blocked") && record.HTTPStatus == nil
		case "results[]", "url", "title", "snippet", "site_name", "date", "authority", "text", "chunks", "chunks[].text", "chunks[].score":
			valid = record.Event == "invalid_field" && record.HTTPStatus == nil
		}
	case "web_decode", "web_contract":
		valid = record.Event == "invalid_field" && record.Field == "result" && record.HTTPStatus == nil
	}
	if !valid || (record.Field != "" && record.Event != "invalid_field") {
		return
	}
	if record.Stage == "web_http_response" && record.HTTPStatus != nil && *record.HTTPStatus != http.StatusOK {
		value := false
		w.billable = &value
	}
	entry := struct {
		Component   string `json:"component"`
		OperationID string `json:"operation_id"`
		webDiagnostic
	}{"builtin_web", w.operation, record}
	encoded, err := json.Marshal(entry)
	if err == nil {
		w.count++
		_, _ = w.target.Write(append(encoded, '\n'))
	}
}
