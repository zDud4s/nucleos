// Applies the theme before first paint. `?theme=dark|light` (set by the shell's "Learn more") wins;
// otherwise the operating system decides. Sets nothing but `data-theme` and keeps no storage, so
// the docs share no state with the shell.
(function () {
  var asked = /[?&]theme=(dark|light)(?:&|#|$)/.exec(location.search);
  var light = !!matchMedia("(prefers-color-scheme: light)").matches;
  document.documentElement.dataset.theme = asked ? asked[1] : light ? "light" : "dark";
})();
