import { bindPrefetchClient } from "../lib/prefetch";
import React from "react";
import type { Root } from "react-dom/client";
import { ToastProvider } from "../ui/toast";
import { QueryClientProvider, type QueryClient } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { MotionConfig } from "motion/react";
import { transition } from "../lib/motion";
import { lastPlace, rememberPlace } from "./last-place";
import { installPacing } from "./pacing";
import { webHistoryEnabled } from "../lib/web-history";
import { createAppRouter, QUICK_CAPTURE_PATH } from "../router";

let teardown: (() => void) | null = null;

/**
 * The main window: the router, every page, and the pacing that slows the polls of a window
 * nobody is using.
 *
 * A module of its own so `main.tsx` can load it with a dynamic import. The notch loads the same
 * bundle, and while the router was a static import every one of its pages was downloaded, parsed
 * and evaluated in a window that draws a quota ring and nothing else.
 */
export function mountMainWindow(root: Root, queryClient: QueryClient): void {
  // The remote build mounts again after a re-pair: release what the previous mount installed.
  teardown?.();
  const stopPacing = installPacing(queryClient);
  bindPrefetchClient(queryClient);

  /**
   * Opened where it was left, and remembered as it moves.
   *
   * `onResolved` and not `onBeforeLoad`: what is worth remembering is where the window ENDED UP,
   * and a navigation that is redirected away resolves somewhere else than it started. Subscribed
   * once, out here beside the router it belongs to, because the router lives for the life of the
   * window and an effect inside a component would attach and detach with a re-render.
   */
  const router = createAppRouter(lastPlace(), { browserHistory: webHistoryEnabled() });
  teardown = () => {
    stopPacing();
    // Browser history patches `window.history` and listens for `popstate`.
    router.history.destroy();
  };
  router.subscribe("onResolved", ({ toLocation }) => {
    // The quick-capture window shares this storage and must never write the main window's place.
    if (toLocation.pathname === QUICK_CAPTURE_PATH) return;
    rememberPlace(toLocation.pathname);
  });

  root.render(
    <React.StrictMode>
      <QueryClientProvider client={queryClient}>
        {/* WAAPI ignores the CSS reduced-motion clamp, so `motion` is asked to honour it here. */}
        <MotionConfig reducedMotion="user" transition={transition}>
          <ToastProvider>
            <RouterProvider router={router} />
          </ToastProvider>
        </MotionConfig>
      </QueryClientProvider>
    </React.StrictMode>,
  );
}
