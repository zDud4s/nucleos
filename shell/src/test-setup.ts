import { afterEach, vi } from "vitest";
import { configure } from "@testing-library/dom";
import { cleanup } from "@testing-library/react";

// Testing Library gives a `findBy*` query one second, a budget for the machine and not for the
// assertion: on a loaded machine the timers and MutationObserver callbacks behind `waitFor` run
// late, and the queries that failed were correct but one tick short. The slack is for the
// scheduler, not permission for a slow assertion.
//
// It was 3 seconds until ticket #536: on a loaded machine a gate with no shell change failed 8
// tests, among them a `findByRole` over the whole app in `Workflows.test.tsx`. Load as the cause
// is inferred, not reproduced. Ten seconds costs nothing on a passing query; a failing one reports
// later.
//
// Configured through `@testing-library/dom` on purpose: `@testing-library/react`'s `configure`
// wraps this one, but both write to the single DTL config object that backs `screen`.
configure({ asyncUtilTimeout: 10_000 });

// The wait above only fits if the test may last long enough to hold it. vitest charges its
// per-test timeout for the whole test, and contention dilates wall time roughly fourfold (756 ms
// in isolation was 3026 ms in a loaded suite). The 5 s default is a ceiling apart from the query
// budget, as a *synchronous* test killed at 5000 ms showed. Ticket #536 later saw a whole-app test
// in `Workspace.test.tsx` killed at 15000 ms.
//
// The two numbers are a pair: 45 s holds several slow waits of up to 10 s each, so a query that
// never succeeds still ends in an informative "unable to find" dump rather than an opaque "test
// timed out". `vitest.config.ts` carries the same value; change them together. A test that passes
// its own, smaller timeout keeps that one.
vi.setConfig({ testTimeout: 45_000 });

// Testing Library only self-registers its unmount hook when the runner injects
// globals, and this suite imports its helpers explicitly. Without this, a
// component left mounted keeps its poll running into the next test.
afterEach(cleanup);

// jsdom implements no scrolling at all, so `scrollIntoView` is simply absent and calling it throws
// out of the effect that does it. A real WebView2 has it; this keeps the gap in the test environment
// from reading as a fault in the component that follows a conversation downwards.
// Typed through a widened view of the prototype on purpose: the DOM lib declares `scrollIntoView`
// as always present, so an `in` check narrows the negative branch to `never` and fails to compile.
// The absence is a fact about jsdom, not about the type.
// Guarded because files that render nothing run in the `node` environment, which has no `Element`.
if (typeof Element !== "undefined") {
  const elementProto = Element.prototype as { scrollIntoView?: () => void };
  elementProto.scrollIntoView ??= () => {};
}

// The same kind of gap, one layer up: jsdom implements no layout, so it ships no
// `ResizeObserver`. `cmdk` — the list inside the conversation finder — constructs one on
// mount, and the bare `ReferenceError` that follows unmounts the whole tree into the
// router's error boundary, so the failure reads as "the palette does not render" rather
// than "this environment has no layout".
//
// A stub that observes nothing is the honest shape of it: there are no sizes to report
// here, and a fake that invented some would let a test assert behaviour no browser
// would reproduce.
class NoLayoutResizeObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}
const withObserver = globalThis as { ResizeObserver?: typeof ResizeObserver };
withObserver.ResizeObserver ??= NoLayoutResizeObserver as unknown as typeof ResizeObserver;

// `motion` animates through the Web Animations API, and happy-dom's `Animation.cancel()` rejects
// the animation's `finished` promise with an AbortError that nothing awaits, which vitest reports as
// an unhandled rejection whenever a polled row's animation is interrupted (or the test ends mid-
// flight). Removing `animate` makes motion fall back to its own JS-driven animation, which has no
// such promise; the animations are never inspected here, only the DOM they leave behind.
if (typeof Element !== "undefined") {
  delete (Element.prototype as { animate?: unknown }).animate;
}

// Errors and refusals are toasts now. A Toaster is mounted for every test so assertions on their
// text still find it; the store is emptied between tests so a toast cannot leak or dedupe across.
if (typeof document !== "undefined") {
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { Toaster, toastManager } = await import("./ui/toast");
  const host = document.createElement("div");
  host.setAttribute("data-test-toaster", "");
  document.body.appendChild(host);
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  act(() => createRoot(host).render(createElement(Toaster)));
  afterEach(() => {
    act(() => toastManager.clear());
    if (!host.isConnected) document.body.appendChild(host);
  });
}
