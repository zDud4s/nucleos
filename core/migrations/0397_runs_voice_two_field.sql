-- The voice supervisor's answer as two stored fields (voice-supervisor phase 2 spec, section 7).
-- Renumbered from 0395, which master's `0395_capacity_auto_modes.sql` took first.
--
-- `voice_speech` is the two or three sentences meant to be said aloud; `voice_detail` is the long
-- form, shown on screen and synthesized only when somebody asks for it ("read me that"). They are
-- separate COLUMNS so that "detail is never synthesized unasked" is a property of which column a
-- reader opens, not of a length rule: every synthesis path reads `voice_speech` and nothing else.
--
-- A synthetic turn (text the core generated locally: a discard question, a `create` confirmation, a
-- degradation notice) is an ordinary `runs` row with `voice_speech` set and no owner question, so the
-- existing `GET /voice/turns/{turn_id}/speech/{index}` speaks it. NULL on both for every other run.

ALTER TABLE runs ADD COLUMN voice_speech TEXT;
ALTER TABLE runs ADD COLUMN voice_detail TEXT;
