package adapter

import (
	"context"
	"errors"
	"net/url"
	"testing"

	"nucleoschannelkit/contract"
	"nucleoschannelkit/kit"

	"nucleostelegram/telegram"
)

// topicBot records createForumTopic calls and answers with id or err.
type topicBot struct {
	fakeSendBot
	chats []int64
	names []string
	id    int64
	err   error
}

func (b *topicBot) CreateForumTopic(_ context.Context, chatID int64, name string) (int64, error) {
	b.chats = append(b.chats, chatID)
	b.names = append(b.names, name)
	return b.id, b.err
}

func TestCreateTopicReturnsThreadID(t *testing.T) {
	bot := &topicBot{id: 77}
	thread, err := New(bot, nil).CreateTopic(context.Background(), "-100123", "nucleos")
	if err != nil {
		t.Fatal(err)
	}
	if thread != "77" {
		t.Fatalf("thread = %q, want 77", thread)
	}
	if len(bot.chats) != 1 || bot.chats[0] != -100123 || bot.names[0] != "nucleos" {
		t.Fatalf("calls = %v %v", bot.chats, bot.names)
	}
}

func TestCreateTopicRefusesBadConversation(t *testing.T) {
	for _, conversation := range []string{"nope", "-100123:5"} {
		bot := &topicBot{id: 1}
		_, err := New(bot, nil).CreateTopic(context.Background(), conversation, "x")
		var ee *kit.ExecError
		if !errors.As(err, &ee) || ee.Retryable || ee.Reason != "invalid_action" {
			t.Fatalf("%q: err = %v", conversation, err)
		}
		if len(bot.chats) != 0 {
			t.Fatalf("%q reached the Bot API", conversation)
		}
	}
}

func TestCreateTopicFailures(t *testing.T) {
	api := func(status int, desc string) error {
		return &telegram.APIError{Method: "createForumTopic", StatusCode: status, Description: desc}
	}
	cases := []struct {
		name      string
		err       error
		retryable bool
		reason    string
	}{
		{"not a forum", api(400, "Bad Request: the chat is not a forum"), false, contract.ReasonNotForum},
		{"no rights", api(400, "Bad Request: not enough rights to create a topic"), false, contract.ReasonNoRights},
		{"no rights as 403", api(403, "Forbidden: Not Enough Rights to create a topic"), false, contract.ReasonNoRights},
		{"thread not found", api(400, "Bad Request: message thread not found"), false, contract.ReasonThreadNotFound},
		{"rate limited", api(429, "Too Many Requests"), true, "rate_limited"},
		{"network", &url.Error{Op: "Post", URL: "x", Err: errors.New("connection reset")}, true, "network"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := New(&topicBot{err: tc.err}, nil).CreateTopic(context.Background(), "-100123", "x")
			var ee *kit.ExecError
			if !errors.As(err, &ee) {
				t.Fatalf("err = %v, want an *ExecError", err)
			}
			if ee.Retryable != tc.retryable || ee.Reason != tc.reason {
				t.Fatalf("got retryable=%v reason=%q, want %v %q", ee.Retryable, ee.Reason, tc.retryable, tc.reason)
			}
		})
	}
}
