# Owner-tab attach: protocol for the daemon

Spec: `2026-11-18-agente-nas-abas-do-dono-design.md` §3 and §4. The full wire contract is the doc
comment in `sidecars/browser/browser/ownertab.go`; the implementation is in `chrome/ownertab.go`
(containment), `pool/ownertab.go` (one lease per tab) and `serve/ownertab.go` (routes). This file
maps the spec's vocabulary to that wire, for the daemon branch.

All routes are `POST`, JSON, daemon-token authorized.

| Spec word | Wire |
|---|---|
| attach | `POST /owner/attach {"cdp_http","target_id"}` -> `{"session","site"}`. The `target_id` must be in the owner's `/json/list` and of type `page`; the returned session id then works on `/snapshot`, `/act`, `/look`, ... |
| detach | `POST /owner/detach {"session_id"}` -> 204 (tab stays open). `/close` does the same. Idle for 30 s (`OwnerIdleTimeout`): the sidecar detaches by itself. |
| allow_site | `POST /owner/sites {"session_id","sites":[...]}` -> 204. The set starts as the tab's eTLD+1 at attach (`site` in the attach reply). |
| nav_suspended | An element of `POST /owner/navigations {"session_id","wait_ms"}` (long poll, each element delivered once): `{"id","session_id","url","site"}`. |
| approve / refuse | `POST /owner/navigation/answer {"session_id","id","allow"}` -> 204. `allow:true` continues the navigation and adds its site to the set; `false` fails it (`ERR_BLOCKED_BY_CLIENT`). |
| pause | `POST /owner/human {"session_id"}` -> 204, then `/owner/detach`. |

## Error codes

- `tab_busy`: `409 {"error":"tab_busy"}` on `/owner/attach`; the tab already has a lease.
- `tab_gone`: `404` on any verb of a session id. The tab was closed, the owner's browser went away
  or the idle detach ran. `404` on `/owner/attach` itself means the target is not a listed page.
- `site_pending`: the daemon's own code. The sidecar does not emit it; it only holds the
  navigation (up to 2 min, `OwnerNavigationHold`) and then denies it. The daemon answers the
  agent `site_pending` while a suspended navigation has no verdict, and creates the owner decision
  from the `nav_suspended` element.
- `400` bad `cdp_http`/missing field; `409` session limit; `501` driver cannot attach.

## Containment

`Fetch` is enabled on the leased target only, for main-frame `Document` requests. A different
eTLD+1 is paused until answered; sub-resources and iframes are never intercepted. Refused before
being written: `Target.createTarget`, `Storage.*`, `Network.getCookies`, `Network.getAllCookies`;
other targets are never attached. No script verb; `upload` is refused.
