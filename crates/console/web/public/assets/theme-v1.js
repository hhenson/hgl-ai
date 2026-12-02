// Apply the chosen theme before first paint, so a dark-screen reader never sees the
// light page flash. The SPA's ThemeProvider keeps it current afterwards. The console's
// CSP allows only same-origin scripts, and this file is one (docs/owner.md §3).
(function () {
  var preference = "system";
  try {
    preference = localStorage.getItem("hgl.theme") || "system";
  } catch (_) {
    // Storage blocked: follow the OS this load.
  }
  var dark = false;
  try {
    dark = window.matchMedia("(prefers-color-scheme: dark)").matches;
  } catch (_) {
    // No matchMedia: the light palette is the safe default.
  }
  var theme = preference === "light" || preference === "dark"
    ? preference
    : dark ? "dark" : "light";
  document.documentElement.setAttribute("data-theme", theme);
})();
