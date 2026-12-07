# Node Handoff

Node ID: db57e467-33e9-473b-bab2-7b0939b4c5ee
Root ID: 7f9c286d-74d2-429c-9d3e-41852bc37c3b
Status: done
Role: leaf
Outcome: done
Contract used: C2 C3 C4 C5 C6 C7 C8 C9 C10 C11

Audit of channelkit/contract + fixtures against Anexo C found no functional gap; one test rename.

## Summary
Compared 115 spec fixtures to the tree by JSON value (UseNumber): 111 identical. The 4 diffs
(hello/telegram-full, hello/compat-newer-minor, hello/response, errors/contract-version) are version
bumps (contract.Version 1.2.0), deliberate. capabilities/full.json has one extra expected `edit`
action in turn_finished (commit a8433061e, streaming progress edits), deliberate; Rust conformance.rs
expects send,edit,edit,send. 8 index entries have no spec counterpart (generation fixtures,
renew/request-*, progress-edits): post-spec additions.

Code audit: DecodeStrict/Lenient, DecodeAction (action_rescue.go), Compatible, AckFromResult,
Retryable, Permanent, Classify, EventResponse.Advance and MaxRetryAfterMS=86400000 exist. The fixtures
package is imported only by tests and by test-support packages fakecore and adaptertest, which no
non-test code imports. .gitattributes already has `-text` for the fixtures dir. Behaviour tests exist
(batch with an invalid action keeps the others, rescue acks, Classify tables).

## What was done
- Renamed TestConformance to TestEveryFixtureConforms (spec name every_fixture_conforms).
- go build, vet and test ./... in sidecars/lib/channelkit: all pass.

## Decisions
- Version-bump and progress-edits differences are not reverted.

## Files touched
- sidecars/lib/channelkit/contract/conformance_test.go
- contract/zz_tmp_specdiff_test.go: emptied to a package stub (my throwaway; the hook blocked rm).
- this handoff file (delete it after reading).

## Commands for the root
- Delete untracked sidecars/lib/channelkit/contract/zz_tmp_specdiff_test.go and this handoff file;
  `git rm sidecars/lib/channelkit/contract/zz_spec_audit_test.go` (tracked empty stub).

## Open items
- None functional.
