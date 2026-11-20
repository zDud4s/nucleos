Node ID: fbb3b556-bed6-4b14-b8a7-890b321ac830
Root ID: 6797d41a-7571-464f-9730-b3a9328b9287
Status: done
Role: leaf
Outcome: done
Contract used: none

## Summary
Shell UI of spec agente-nas-abas-do-dono done (uncommitted in worktree). Binding picker in the omnibox (project then conversation/tree/None); tab states bound/driving/paused with agent outline, bar "Agente a conduzir"+Retomar / Devolver, nav disabled, hidden-driven dot; state shown only from daemon rows. AgentPanel: project-only picker with no project, composer when bound, create-and-bind, tree header, site approval Permitir/Recusar. Vitest: AgentPanel 15, OwnerAgent 7, BrowserPage 36, browser-agent-chat 11 pass; tsc clean; check_invariants no output. No Rust changed. This handoff file is working material: do not commit it.

## What was done
- data/browser-owner-agent.ts: types, queries (useOwnerTabs, useBindable, useApprovals), actions (bind/unbind/pause/resume), per-tab chosen project.
- pages/TabBindingPicker.tsx and pages/OwnerAgentBar.tsx: picker and Retomar/Devolver bar.
- BrowserPage.tsx and browser-page.css: bound mark, driving outline, disabled nav, hidden-driven dot.
- AgentPanel.tsx and agent-panel.css: project-only picker, composer, create-and-bind (createBrowserTask bindTo), tree header, site approvals; fixed an early return hiding the tree header.
- Tests: AgentPanel, OwnerAgent (new), BrowserPage, browser-agent-chat.

## Decisions
none

## Files touched
shell/src/data/browser-owner-agent.ts, shell/src/data/browser-agent-chat.ts (+test), shell/src/pages/{AgentPanel,BrowserPage,OwnerAgentBar,TabBindingPicker}.tsx, shell/src/pages/OwnerAgent.test.tsx, AgentPanel.test.tsx, BrowserPage.test.tsx, browser-page.css, agent-panel.css, shell/tests/handoff-shell-ui.md (this file; delete, do not commit)

## Commands for the root
cd shell && npx vitest run src/pages/AgentPanel.test.tsx src/pages/OwnerAgent.test.tsx src/pages/BrowserPage.test.tsx src/data/browser-agent-chat.test.ts
cd shell && npx tsc --noEmit -p .

## Open items / next step
none. Assumes core exposes Tauri commands browser_tab_bind(tabId, conversationId, treeId, project, url) and browser_tab_unbind(tabId).

## Contract request
none
