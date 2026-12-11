package kit

import (
	"context"

	"nucleoschannelkit/contract"
)

// Adapter is the platform side of a channel: the Runner leases actions from the
// core and hands them to it.
type Adapter interface {
	// Capabilities is what the adapter declares in its hello.
	Capabilities() contract.Capabilities
	// Execute performs one action on the platform and returns the platform refs of
	// the messages it produced (none is valid: an ok without refs is a success).
	// Failures are classified with Retryable / Permanent; a cancelled ctx means
	// shutdown and produces no ack.
	Execute(ctx context.Context, a contract.Action) (platformRefs []string, err error)
	// Typing shows a typing indicator in a conversation. It is best-effort: its
	// error is only logged and nothing is acknowledged.
	Typing(ctx context.Context, conversation string) error
}

// TopicCreator is the optional interface of an adapter that can create topics.
// The Runner hands it create_topic actions instead of calling Execute; a
// create_topic reaching an adapter that does not implement it fails permanently.
// Implementing it does not declare anything: the adapter sets Topics in its
// Capabilities, and Guard rejects the action when it does not.
type TopicCreator interface {
	// CreateTopic creates a topic called name in the chat conversation (a chat
	// ref without thread) and returns the new thread id as a decimal string.
	// Failures are classified as in Execute; contract.ReasonNotForum,
	// ReasonNoRights and ReasonThreadNotFound are Permanent.
	CreateTopic(ctx context.Context, conversation, name string) (threadID string, err error)
}

// TopicRenamer is the optional interface of an adapter that can rename topics in
// place. The Runner hands it rename_topic actions instead of calling Execute; a
// rename_topic reaching an adapter that does not implement it fails permanently.
// As with TopicCreator, the adapter declares Topics in its Capabilities.
type TopicRenamer interface {
	// RenameTopic renames the topic threadID (a decimal string) of the chat
	// conversation to name. A platform answering that nothing changed is a success.
	// Failures are classified as in Execute.
	RenameTopic(ctx context.Context, conversation, threadID, name string) error
}
