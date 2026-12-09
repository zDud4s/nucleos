// Applies the theme before first paint. Precedence: `?theme=dark|light` (set by the shell's
// "Learn more"), then the value remembered for this window, then the operating system. The asked
// theme is kept in `sessionStorage` under a docs-only key so it survives in-site navigation;
// sessionStorage is per window and never shared with the shell, and no persistent storage is used.
(function () {
  var KEY = "nucleos-docs-theme";
  var asked = /[?&]theme=(dark|light)(?:&|#|$)/.exec(location.search);
  var kept = null;
  try {
    if (asked) sessionStorage.setItem(KEY, asked[1]);
    else kept = sessionStorage.getItem(KEY);
  } catch (e) {}
  if (kept !== "dark" && kept !== "light") kept = null;
  var light = !!matchMedia("(prefers-color-scheme: light)").matches;
  document.documentElement.dataset.theme = asked ? asked[1] : kept || (light ? "light" : "dark");
})();
