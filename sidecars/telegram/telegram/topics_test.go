package telegram

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestEditForumTopicBody(t *testing.T) {
	fake, client := newExAPI(t, `true`)
	if err := client.EditForumTopic(context.Background(), -100123, 42, "Work"); err != nil {
		t.Fatalf("EditForumTopic() error = %v", err)
	}
	if fake.method != "editForumTopic" {
		t.Errorf("method = %q, want editForumTopic", fake.method)
	}
	if len(fake.body) != 3 || fake.body["chat_id"] != float64(-100123) ||
		fake.body["message_thread_id"] != float64(42) || fake.body["name"] != "Work" {
		t.Errorf("body = %#v", fake.body)
	}
}

// failingAPI answers every call with a 400 carrying description.
func failingAPI(t *testing.T, description string) *Client {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusBadRequest)
		_, _ = w.Write([]byte(`{"ok":false,"error_code":400,"description":"` + description + `"}`))
	}))
	t.Cleanup(server.Close)
	client := New("123:SECRET-TOKEN")
	client.apiBase = server.URL
	return client
}

func TestEditForumTopicNotModifiedIsSuccess(t *testing.T) {
	client := failingAPI(t, "Bad Request: TOPIC_NOT_MODIFIED")
	if err := client.EditForumTopic(context.Background(), -100123, 42, "Work"); err != nil {
		t.Fatalf("TOPIC_NOT_MODIFIED must be a success, got %v", err)
	}
}

func TestEditForumTopicOtherFailuresAreErrors(t *testing.T) {
	client := failingAPI(t, "Bad Request: not enough rights to manage topics")
	err := client.EditForumTopic(context.Background(), -100123, 42, "Work")
	if err == nil || IsTopicNotModified(err) {
		t.Fatalf("err = %v, want a failure", err)
	}
}

func TestCreateForumTopicBodyAndThreadID(t *testing.T) {
	fake, client := newExAPI(t, `{"message_thread_id":42,"name":"nucleos"}`)
	id, err := client.CreateForumTopic(context.Background(), -100123, "nucleos")
	if err != nil {
		t.Fatalf("CreateForumTopic() error = %v", err)
	}
	if id != 42 {
		t.Errorf("thread id = %d, want 42", id)
	}
	if fake.method != "createForumTopic" {
		t.Errorf("method = %q, want createForumTopic", fake.method)
	}
	if len(fake.body) != 2 || fake.body["chat_id"] != float64(-100123) || fake.body["name"] != "nucleos" {
		t.Errorf("body = %#v", fake.body)
	}
}

func TestCreateForumTopicWithoutThreadIDFails(t *testing.T) {
	_, client := newExAPI(t, `{}`)
	if _, err := client.CreateForumTopic(context.Background(), 1, "x"); err == nil {
		t.Fatal("a result with no message_thread_id must be an error")
	}
}
