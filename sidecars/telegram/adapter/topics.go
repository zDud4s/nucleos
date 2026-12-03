package adapter

import (
	"context"
	"strconv"

	"nucleoschannelkit/kit"
)

var _ kit.TopicCreator = (*Adapter)(nil)

// CreateTopic opens a forum topic in the conversation and returns its thread id. The conversation
// must be a bare chat: a topic cannot be opened inside another topic.
func (a *Adapter) CreateTopic(ctx context.Context, conversation, name string) (string, error) {
	dest, ok := parseDestination(conversation)
	if !ok || dest.ThreadID != 0 {
		return "", kit.Permanent("invalid_action")
	}
	threadID, err := a.bot.CreateForumTopic(ctx, dest.ChatID, name)
	if err != nil {
		return "", Classify(err)
	}
	return strconv.FormatInt(threadID, 10), nil
}
