// Runs before first paint: marks the page as scripted, so tab panels can start
// hidden (see `.js [data-panel]` in app.css), and applies the saved theme.
document.documentElement.classList.add("js");
try {
  const theme = localStorage.getItem("theme");
  if (theme === "light" || theme === "dark") {
    document.documentElement.dataset.theme = theme;
  }
} catch {
  /* site storage is off; follow the system theme */
}
