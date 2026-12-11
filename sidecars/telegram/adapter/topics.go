package adapter

import (
	"context"
	"strconv"

	"nucleoschannelkit/kit"
)

var (
	_ kit.TopicCreator = (*Adapter)(nil)
	_ kit.TopicRenamer = (*Adapter)(nil)
)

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

// RenameTopic renames the topic threadID of the bare chat conversation in place. The thread id is
// kept, so everything already filed under the topic stays there. A name already equal to the one
// asked for is a success (the client absorbs TOPIC_NOT_MODIFIED).
func (a *Adapter) RenameTopic(ctx context.Context, conversation, threadID, name string) error {
	dest, ok := parseDestination(conversation)
	if !ok || dest.ThreadID != 0 {
		return kit.Permanent("invalid_action")
	}
	thread, err := strconv.ParseInt(threadID, 10, 64)
	if err != nil || thread <= 0 {
		return kit.Permanent("invalid_action")
	}
	if err := a.bot.EditForumTopic(ctx, dest.ChatID, thread, name); err != nil {
		return Classify(err)
	}
	return nil
}
