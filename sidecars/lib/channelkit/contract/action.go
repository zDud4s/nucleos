package contract

import (
	"encoding/json"
	"fmt"
	"strconv"
)

// ActionType discriminates an outbox action.
type ActionType string

const (
	ActionSend         ActionType = "send"
	ActionEdit         ActionType = "edit"
	ActionAnswerAction ActionType = "answer_action"
	ActionCreateTopic  ActionType = "create_topic"
	ActionRenameTopic  ActionType = "rename_topic"
)

// Failure reasons of topic actions that the core matches. All are permanent
// (retryable: false).
const (
	ReasonNotForum       = "not_forum"
	ReasonNoRights       = "no_rights"
	ReasonThreadNotFound = "thread_not_found"
)

// UnmarshalJSON accepts only the known action types; any other is a decode error.
func (t *ActionType) UnmarshalJSON(b []byte) error {
	var s string
	if err := json.Unmarshal(b, &s); err != nil {
		return err
	}
	switch ActionType(s) {
	case ActionSend, ActionEdit, ActionAnswerAction, ActionCreateTopic, ActionRenameTopic:
		*t = ActionType(s)
		return nil
	}
	return fmt.Errorf("unknown action type %q", s)
}

// OutPartType discriminates an outbound message part. There is no "unsupported"
// on the way out: that part exists only on input.
type OutPartType string

const (
	OutText  OutPartType = "text"
	OutImage OutPartType = "image"
	OutFile  OutPartType = "file"
	OutAudio OutPartType = "audio"
)

// UnmarshalJSON accepts only the four outbound part types.
func (t *OutPartType) UnmarshalJSON(b []byte) error {
	var s string
	if err := json.Unmarshal(b, &s); err != nil {
		return err
	}
	switch OutPartType(s) {
	case OutText, OutImage, OutFile, OutAudio:
		*t = OutPartType(s)
		return nil
	}
	return fmt.Errorf("unknown outbound part type %q", s)
}

// outPartRaw is the wire form of an outbound part: every field any type may
// carry, optional; validate enforces the per-type rules.
type outPartRaw struct {
	Type    *OutPartType `json:"type" kit:"required"`
	Text    *string      `json:"text,omitempty"`
	Media   *string      `json:"media,omitempty"`
	Caption *string      `json:"caption,omitempty"`
	Name    *string      `json:"name,omitempty"`
	Mime    *string      `json:"mime,omitempty"`
}

// buttonRaw is the wire form of one inline button.
type buttonRaw struct {
	Label *string `json:"label" kit:"required"`
	Token *string `json:"token" kit:"required"`
}

// actionRaw is the wire form of an outbox action: the fields of every action type,
// optional. Validate dispatches on Type and enforces the per-type presence rules.
type actionRaw struct {
	ID                 *uint64       `json:"id" kit:"required"`
	Type               *ActionType   `json:"type" kit:"required"`
	Conversation       *string       `json:"conversation" kit:"required"`
	ReplyTo            *uint64       `json:"reply_to,omitempty"`
	ReplyToPlatformRef *string       `json:"reply_to_platform_ref,omitempty"`
	Target             *uint64       `json:"target,omitempty"`
	TargetPlatformRefs []string      `json:"target_platform_refs,omitempty"`
	ActionRef          *string       `json:"action_ref,omitempty"`
	Text               *string       `json:"text,omitempty"`
	Parts              []outPartRaw  `json:"parts,omitempty"`
	Buttons            [][]buttonRaw `json:"buttons,omitempty"`
	Silent             bool          `json:"silent,omitempty"`
	Generation         *uint64       `json:"generation,omitempty"`
	Name               *string       `json:"name,omitempty"`
	ThreadID           *string       `json:"thread_id,omitempty"`
}

// Validate checks the fields common to all actions, then the rules of the type.
func (a *actionRaw) Validate() *Error {
	if *a.ID == 0 {
		return errRange("/id")
	}
	if a.Generation != nil && *a.Generation == 0 {
		return errRange("/generation")
	}
	if err := checkRef(*a.Conversation, "/conversation"); err != nil {
		return err
	}
	if a.ThreadID != nil && *a.Type != ActionRenameTopic {
		return errForbidden("/thread_id")
	}
	switch *a.Type {
	case ActionSend:
		if err := firstForbidden(
			a.Target != nil, "/target", a.TargetPlatformRefs != nil, "/target_platform_refs",
			a.ActionRef != nil, "/action_ref", a.Text != nil, "/text", a.Name != nil, "/name"); err != nil {
			return err
		}
		return a.validateSend()
	case ActionEdit:
		return a.validateEdit()
	case ActionAnswerAction:
		return a.validateAnswer()
	case ActionCreateTopic:
		return a.validateCreateTopic()
	case ActionRenameTopic:
		return a.validateRenameTopic()
	}
	return &Error{Code: CodeDecode, At: "/type"}
}

// firstForbidden takes (isSet, pointer) pairs and returns a forbidden error for the
// first field that is set.
func firstForbidden(pairs ...any) *Error {
	for i := 0; i+1 < len(pairs); i += 2 {
		if pairs[i].(bool) {
			return errForbidden(pairs[i+1].(string))
		}
	}
	return nil
}

func (a *actionRaw) validateEdit() *Error {
	if err := firstForbidden(
		a.ReplyTo != nil, "/reply_to", a.ReplyToPlatformRef != nil, "/reply_to_platform_ref",
		a.ActionRef != nil, "/action_ref", a.Text != nil, "/text", a.Name != nil, "/name"); err != nil {
		return err
	}
	if a.Target == nil {
		return errRequiredIf("/target")
	}
	if *a.Target == 0 {
		return errRange("/target")
	}
	if a.TargetPlatformRefs == nil {
		return errRequiredIf("/target_platform_refs")
	}
	if len(a.TargetPlatformRefs) == 0 {
		return errEmpty("/target_platform_refs")
	}
	for i, ref := range a.TargetPlatformRefs {
		at := "/target_platform_refs/" + strconv.Itoa(i)
		if ref == "" {
			return errEmpty(at)
		}
		if err := checkRef(ref, at); err != nil {
			return err
		}
	}
	if a.Parts == nil {
		return &Error{Code: CodeDecode, At: "/parts"}
	}
	if err := validateOutParts(a.Parts); err != nil {
		return err
	}
	return validateButtons(a.Buttons)
}

func (a *actionRaw) validateAnswer() *Error {
	if err := firstForbidden(
		a.ReplyTo != nil, "/reply_to", a.ReplyToPlatformRef != nil, "/reply_to_platform_ref",
		a.Target != nil, "/target", a.TargetPlatformRefs != nil, "/target_platform_refs",
		a.Parts != nil, "/parts", a.Buttons != nil, "/buttons", a.Name != nil, "/name"); err != nil {
		return err
	}
	if a.ActionRef == nil {
		return errRequiredIf("/action_ref")
	}
	if *a.ActionRef == "" {
		return errEmpty("/action_ref")
	}
	if err := checkRef(*a.ActionRef, "/action_ref"); err != nil {
		return err
	}
	if a.Text == nil {
		return errRequiredIf("/text")
	}
	return nil
}

// validateCreateTopic allows only the name beyond the common fields.
func (a *actionRaw) validateCreateTopic() *Error {
	if err := firstForbidden(
		a.ReplyTo != nil, "/reply_to", a.ReplyToPlatformRef != nil, "/reply_to_platform_ref",
		a.Target != nil, "/target", a.TargetPlatformRefs != nil, "/target_platform_refs",
		a.Parts != nil, "/parts", a.Buttons != nil, "/buttons", a.Silent, "/silent",
		a.ActionRef != nil, "/action_ref", a.Text != nil, "/text"); err != nil {
		return err
	}
	if a.Name == nil {
		return errRequiredIf("/name")
	}
	if *a.Name == "" {
		return errEmpty("/name")
	}
	return checkRef(*a.Name, "/name")
}

// validateRenameTopic allows only the thread (a decimal thread id) and the new name
// beyond the common fields.
func (a *actionRaw) validateRenameTopic() *Error {
	if err := firstForbidden(
		a.ReplyTo != nil, "/reply_to", a.ReplyToPlatformRef != nil, "/reply_to_platform_ref",
		a.Target != nil, "/target", a.TargetPlatformRefs != nil, "/target_platform_refs",
		a.Parts != nil, "/parts", a.Buttons != nil, "/buttons", a.Silent, "/silent",
		a.ActionRef != nil, "/action_ref", a.Text != nil, "/text"); err != nil {
		return err
	}
	if a.ThreadID == nil {
		return errRequiredIf("/thread_id")
	}
	if !decimalThread(*a.ThreadID) {
		return errGrammar("/thread_id")
	}
	if a.Name == nil {
		return errRequiredIf("/name")
	}
	if *a.Name == "" {
		return errEmpty("/name")
	}
	return checkRef(*a.Name, "/name")
}

// decimalThread reports whether s is a thread id: 1-20 ASCII digits.
func decimalThread(s string) bool {
	if s == "" || len(s) > 20 {
		return false
	}
	for _, c := range s {
		if c < '0' || c > '9' {
			return false
		}
	}
	return true
}

func (a *actionRaw) validateSend() *Error {
	if a.Parts == nil {
		return &Error{Code: CodeDecode, At: "/parts"}
	}
	if a.ReplyTo != nil && *a.ReplyTo == 0 {
		return errRange("/reply_to")
	}
	if a.ReplyToPlatformRef != nil {
		if a.ReplyTo == nil {
			return errForbidden("/reply_to_platform_ref")
		}
		if err := checkRef(*a.ReplyToPlatformRef, "/reply_to_platform_ref"); err != nil {
			return err
		}
	}
	if err := validateOutParts(a.Parts); err != nil {
		return err
	}
	return validateButtons(a.Buttons)
}

// validateOutParts requires at least one part and checks each of them.
func validateOutParts(parts []outPartRaw) *Error {
	if len(parts) == 0 {
		return errEmpty("/parts")
	}
	for i := range parts {
		if err := parts[i].validate("/parts/" + strconv.Itoa(i)); err != nil {
			return err
		}
	}
	return nil
}

// validate applies the per-type rules of an outbound part.
func (p *outPartRaw) validate(at string) *Error {
	forbid := func(name string, set bool) *Error {
		if set {
			return errForbidden(at + "/" + name)
		}
		return nil
	}
	if *p.Type == OutText {
		if p.Text == nil {
			return errRequiredIf(at + "/text")
		}
		if *p.Text == "" {
			return errEmpty(at + "/text")
		}
		for _, f := range []struct {
			name string
			set  bool
		}{{"media", p.Media != nil}, {"mime", p.Mime != nil}, {"caption", p.Caption != nil}, {"name", p.Name != nil}} {
			if err := forbid(f.name, f.set); err != nil {
				return err
			}
		}
		return nil
	}
	// image, file and audio reference a media upload.
	if err := forbid("text", p.Text != nil); err != nil {
		return err
	}
	if p.Media == nil {
		return errRequiredIf(at + "/media")
	}
	if !mediaIDRe.MatchString(*p.Media) {
		return errGrammar(at + "/media")
	}
	if *p.Type == OutImage {
		if err := forbid("mime", p.Mime != nil); err != nil {
			return err
		}
	} else if p.Mime != nil && !mimeRe.MatchString(*p.Mime) {
		return errGrammar(at + "/mime")
	}
	if p.Caption != nil {
		if err := checkRef(*p.Caption, at+"/caption"); err != nil {
			return err
		}
	}
	if *p.Type == OutFile {
		if p.Name == nil {
			return errRequiredIf(at + "/name")
		}
		return checkRef(*p.Name, at+"/name")
	}
	return forbid("name", p.Name != nil)
}

// validateButtons checks the rows of inline buttons: no empty row, a 1-256 byte
// label and a token in the core's grammar.
func validateButtons(rows [][]buttonRaw) *Error {
	for i, row := range rows {
		at := "/buttons/" + strconv.Itoa(i)
		if len(row) == 0 {
			return errEmpty(at)
		}
		for j, b := range row {
			bat := at + "/" + strconv.Itoa(j)
			if *b.Label == "" {
				return errEmpty(bat + "/label")
			}
			if err := checkRef(*b.Label, bat+"/label"); err != nil {
				return err
			}
			if !tokenRe.MatchString(*b.Token) {
				return errGrammar(bat + "/token")
			}
		}
	}
	return nil
}

// OutPart is one part of an outbound message. Only the fields of its Type are set.
type OutPart struct {
	Type    OutPartType `json:"type"`
	Text    string      `json:"text,omitempty"`
	Media   string      `json:"media,omitempty"`
	Caption string      `json:"caption,omitempty"`
	Name    string      `json:"name,omitempty"`
	Mime    string      `json:"mime,omitempty"`
}

// Button is one inline button; Token is the opaque value the core issued.
type Button struct {
	Label string `json:"label"`
	Token string `json:"token"`
}

// Action is one outbox action: Send, Edit, AnswerAction, CreateTopic or RenameTopic.
type Action interface {
	// ActionID is the id of the outbox row the action came from (always >= 1).
	ActionID() uint64
	// Type is the wire discriminator of the action.
	Type() ActionType
	// Lane is the delivery lane: answer_action is Immediate, the rest Ordered.
	Lane() Lane
	// LeaseGeneration is the generation of the lease this delivery was handed out
	// under (contract 1.1); every ack of the action echoes it. Zero: the core sent
	// none (a 1.0 core).
	LeaseGeneration() uint64
}

// Send posts a new message to a conversation.
type Send struct {
	ID                 uint64
	Conversation       string
	ReplyTo            *uint64
	ReplyToPlatformRef string
	Parts              []OutPart
	Buttons            [][]Button
	Silent             bool
	Generation         uint64
}

// ActionID returns the outbox row id.
func (s Send) ActionID() uint64 { return s.ID }

// LeaseGeneration returns the lease generation of the delivery.
func (s Send) LeaseGeneration() uint64 { return s.Generation }

// Type returns ActionSend.
func (Send) Type() ActionType { return ActionSend }

type sendWire struct {
	ID                 uint64     `json:"id"`
	Type               ActionType `json:"type"`
	Conversation       string     `json:"conversation"`
	ReplyTo            *uint64    `json:"reply_to,omitempty"`
	ReplyToPlatformRef string     `json:"reply_to_platform_ref,omitempty"`
	Parts              []OutPart  `json:"parts"`
	Buttons            [][]Button `json:"buttons,omitempty"`
	Silent             bool       `json:"silent,omitempty"`
	Generation         uint64     `json:"generation,omitempty"`
}

// MarshalJSON encodes the action in its wire form, omitting defaults.
func (s Send) MarshalJSON() ([]byte, error) {
	return json.Marshal(sendWire{s.ID, ActionSend, s.Conversation, s.ReplyTo, s.ReplyToPlatformRef, s.Parts, s.Buttons, s.Silent, s.Generation})
}

func convertParts(raw []outPartRaw) []OutPart {
	out := make([]OutPart, len(raw))
	for i, p := range raw {
		o := OutPart{Type: *p.Type}
		if p.Text != nil {
			o.Text = *p.Text
		}
		if p.Media != nil {
			o.Media = *p.Media
		}
		if p.Caption != nil {
			o.Caption = *p.Caption
		}
		if p.Name != nil {
			o.Name = *p.Name
		}
		if p.Mime != nil {
			o.Mime = *p.Mime
		}
		out[i] = o
	}
	return out
}

func convertButtons(raw [][]buttonRaw) [][]Button {
	if len(raw) == 0 {
		return nil
	}
	out := make([][]Button, len(raw))
	for i, row := range raw {
		out[i] = make([]Button, len(row))
		for j, b := range row {
			out[i][j] = Button{Label: *b.Label, Token: *b.Token}
		}
	}
	return out
}

// Edit rewrites a message the adapter already sent. Target is the core id of the
// original send; TargetPlatformRefs are its platform refs (all of them, never empty).
type Edit struct {
	ID                 uint64
	Conversation       string
	Target             uint64
	TargetPlatformRefs []string
	Parts              []OutPart
	Buttons            [][]Button
	Generation         uint64
}

// ActionID returns the outbox row id.
func (e Edit) ActionID() uint64 { return e.ID }

// LeaseGeneration returns the lease generation of the delivery.
func (e Edit) LeaseGeneration() uint64 { return e.Generation }

// Type returns ActionEdit.
func (Edit) Type() ActionType { return ActionEdit }

type editWire struct {
	ID                 uint64     `json:"id"`
	Type               ActionType `json:"type"`
	Conversation       string     `json:"conversation"`
	Target             uint64     `json:"target"`
	TargetPlatformRefs []string   `json:"target_platform_refs"`
	Parts              []OutPart  `json:"parts"`
	Buttons            [][]Button `json:"buttons,omitempty"`
	Generation         uint64     `json:"generation,omitempty"`
}

// MarshalJSON encodes the action in its wire form, omitting defaults.
func (e Edit) MarshalJSON() ([]byte, error) {
	return json.Marshal(editWire{e.ID, ActionEdit, e.Conversation, e.Target, e.TargetPlatformRefs, e.Parts, e.Buttons, e.Generation})
}

// AnswerAction answers a button press (the action_ref of an action event).
type AnswerAction struct {
	ID           uint64
	Conversation string
	ActionRef    string
	Text         string
	Generation   uint64
}

// ActionID returns the outbox row id.
func (a AnswerAction) ActionID() uint64 { return a.ID }

// LeaseGeneration returns the lease generation of the delivery.
func (a AnswerAction) LeaseGeneration() uint64 { return a.Generation }

// Type returns ActionAnswerAction.
func (AnswerAction) Type() ActionType { return ActionAnswerAction }

type answerWire struct {
	ID           uint64     `json:"id"`
	Type         ActionType `json:"type"`
	Conversation string     `json:"conversation"`
	ActionRef    string     `json:"action_ref"`
	Text         string     `json:"text"`
	Generation   uint64     `json:"generation,omitempty"`
}

// MarshalJSON encodes the action in its wire form.
func (a AnswerAction) MarshalJSON() ([]byte, error) {
	return json.Marshal(answerWire{a.ID, ActionAnswerAction, a.Conversation, a.ActionRef, a.Text, a.Generation})
}

// CreateTopic creates a topic named Name in a chat (Conversation carries no
// thread). The ok ack carries platform_refs = [thread_id], a decimal string.
// The core emits it only to an adapter that declared the topics capability.
type CreateTopic struct {
	ID           uint64
	Conversation string
	Name         string
	Generation   uint64
}

// ActionID returns the outbox row id.
func (c CreateTopic) ActionID() uint64 { return c.ID }

// LeaseGeneration returns the lease generation of the delivery.
func (c CreateTopic) LeaseGeneration() uint64 { return c.Generation }

// Type returns ActionCreateTopic.
func (CreateTopic) Type() ActionType { return ActionCreateTopic }

type createTopicWire struct {
	ID           uint64     `json:"id"`
	Type         ActionType `json:"type"`
	Conversation string     `json:"conversation"`
	Name         string     `json:"name"`
	Generation   uint64     `json:"generation,omitempty"`
}

// MarshalJSON encodes the action in its wire form.
func (c CreateTopic) MarshalJSON() ([]byte, error) {
	return json.Marshal(createTopicWire{c.ID, ActionCreateTopic, c.Conversation, c.Name, c.Generation})
}

// RenameTopic renames an existing topic in place: Conversation is the chat (no
// thread), ThreadID the topic's thread id as a decimal string. The ok ack carries
// no platform refs; a platform answering "not modified" counts as ok. The core
// emits it only to an adapter that declared the topics capability.
type RenameTopic struct {
	ID           uint64
	Conversation string
	ThreadID     string
	Name         string
	Generation   uint64
}

// ActionID returns the outbox row id.
func (r RenameTopic) ActionID() uint64 { return r.ID }

// LeaseGeneration returns the lease generation of the delivery.
func (r RenameTopic) LeaseGeneration() uint64 { return r.Generation }

// Type returns ActionRenameTopic.
func (RenameTopic) Type() ActionType { return ActionRenameTopic }

type renameTopicWire struct {
	ID           uint64     `json:"id"`
	Type         ActionType `json:"type"`
	Conversation string     `json:"conversation"`
	ThreadID     string     `json:"thread_id"`
	Name         string     `json:"name"`
	Generation   uint64     `json:"generation,omitempty"`
}

// MarshalJSON encodes the action in its wire form.
func (r RenameTopic) MarshalJSON() ([]byte, error) {
	return json.Marshal(renameTopicWire{r.ID, ActionRenameTopic, r.Conversation, r.ThreadID, r.Name, r.Generation})
}

// ParseAction decodes one outbox action leniently (an output shape: unknown keys
// are ignored). Unknown types and invalid actions return an error; DecodeAction
// wraps this and also builds the rescue ack.
func ParseAction(b []byte) (Action, error) {
	r, err := DecodeLenient[actionRaw](b)
	if err != nil {
		return nil, err
	}
	var generation uint64
	if r.Generation != nil {
		generation = *r.Generation
	}
	switch *r.Type {
	case ActionEdit:
		return Edit{
			ID:                 *r.ID,
			Conversation:       *r.Conversation,
			Target:             *r.Target,
			TargetPlatformRefs: r.TargetPlatformRefs,
			Parts:              convertParts(r.Parts),
			Buttons:            convertButtons(r.Buttons),
			Generation:         generation,
		}, nil
	case ActionAnswerAction:
		return AnswerAction{ID: *r.ID, Conversation: *r.Conversation, ActionRef: *r.ActionRef, Text: *r.Text, Generation: generation}, nil
	case ActionCreateTopic:
		return CreateTopic{ID: *r.ID, Conversation: *r.Conversation, Name: *r.Name, Generation: generation}, nil
	case ActionRenameTopic:
		return RenameTopic{ID: *r.ID, Conversation: *r.Conversation, ThreadID: *r.ThreadID, Name: *r.Name, Generation: generation}, nil
	}
	s := Send{
		ID:           *r.ID,
		Conversation: *r.Conversation,
		ReplyTo:      r.ReplyTo,
		Parts:        convertParts(r.Parts),
		Buttons:      convertButtons(r.Buttons),
		Silent:       r.Silent,
		Generation:   generation,
	}
	if r.ReplyToPlatformRef != nil {
		s.ReplyToPlatformRef = *r.ReplyToPlatformRef
	}
	return s, nil
}
