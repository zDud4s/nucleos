package telegram

import (
	"context"
	"testing"
)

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
