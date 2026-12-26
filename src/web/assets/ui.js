// Dropdown behaviour for the themed form components (views::dropdown).
//
// The component is a native <details class="select-menu"> wrapping real
// radios, so picking a value and submitting it with the form needs no script
// at all. What the browser will not do on its own is close an open menu when
// one of its radios is chosen, or when the click lands anywhere else on the
// page, or echo the chosen option back into the collapsed summary — this file
// adds exactly those three things and nothing else.
//
// A real file rather than hx-on:* attributes because the page CSP forbids
// inline script (see views::page). The listeners sit on the document, so
// they keep working for dropdowns swapped in later by htmx.

(() => {
  const openMenus = () => document.querySelectorAll("details.select-menu[open]");

  document.addEventListener("click", (event) => {
    const clicked = event.target instanceof Element
      ? event.target.closest("details.select-menu")
      : null;
    // A click on a menu's own summary is left alone so the browser's native
    // open/close toggle still runs for it.
    for (const menu of openMenus()) {
      if (menu !== clicked) menu.open = false;
    }
  });

  document.addEventListener("change", (event) => {
    const input = event.target;
    if (!(input instanceof HTMLInputElement) || input.type !== "radio") return;
    const menu = input.closest("details.select-menu");
    if (!menu) return;
    menu.open = false;
    // Echo the pick into the collapsed summary, which otherwise keeps
    // showing whatever the server last rendered.
    const label = input.closest("label");
    const text = label && label.querySelector("span");
    const value = menu.querySelector(".select-value");
    if (text && value) value.textContent = text.textContent;
  });
})();

// Extra-branch rows on the project form. The server renders one row per
// stored branch plus a <template> with an `__i__` placeholder in every field
// name; adding a row clones the template under a fresh number, removing one
// just drops its fieldset (a row that is never posted is a row that is gone).
(() => {
  document.addEventListener("click", (event) => {
    if (!(event.target instanceof Element)) return;

    const remove = event.target.closest("[data-remove-branch]");
    if (remove) {
      const row = remove.closest("[data-branch-row]");
      if (row) row.remove();
      return;
    }

    if (event.target.closest("[data-add-branch]")) {
      const rows = document.getElementById("branch-rows");
      const template = document.getElementById("branch-template");
      if (!rows || !template) return;
      const next = Number(rows.dataset.next || "0");
      rows.dataset.next = String(next + 1);
      rows.insertAdjacentHTML(
        "beforeend",
        template.innerHTML.replaceAll("__i__", String(next)),
      );
    }
  });
})();

// Tabs (views::tabs / views::panel). The active panel follows the URL hash, so
// a tab can be linked to and survives a reload; without a matching hash the
// panel the server marked stays open.
(() => {
  const nav = document.querySelector("[data-tabs]");
  if (!nav) return;
  const panels = [...document.querySelectorAll("[data-panel]")];

  function activate(id) {
    if (!panels.some((panel) => panel.id === id)) return;
    for (const panel of panels) panel.toggleAttribute("data-active", panel.id === id);
    for (const link of nav.querySelectorAll("a")) {
      if (link.hash === `#${id}`) link.setAttribute("aria-current", "true");
      else link.removeAttribute("aria-current");
    }
  }

  nav.addEventListener("click", (event) => {
    const link = event.target.closest("a");
    if (!link || event.metaKey || event.ctrlKey || event.shiftKey) return;
    // Switching a tab should not scroll the page or fill the back button.
    event.preventDefault();
    history.replaceState(null, "", link.hash);
    activate(link.hash.slice(1));
  });
  window.addEventListener("hashchange", () => activate(location.hash.slice(1)));
  activate(location.hash.slice(1));
})();

// Confirmation for anything destructive: a form, or the button that submits
// it, carries `data-confirm="question"`. htmx's own hx-confirm only covers
// requests htmx sends, and these are ordinary form posts.
(() => {
  const dialog = document.getElementById("confirm");
  if (!dialog) return;
  let pending = null;

  document.addEventListener("submit", (event) => {
    const { target: form, submitter } = event;
    if (pending?.approved) {
      pending = null;
      return;
    }
    const question = submitter?.dataset.confirm ?? form.dataset.confirm;
    if (!question) return;
    event.preventDefault();
    pending = { form, submitter, approved: false };
    document.getElementById("confirm-text").textContent = question;
    // The confirming button repeats the label of the one just pressed.
    dialog.querySelector("[data-confirm-yes]").textContent =
      submitter?.textContent.trim() || "Continue";
    dialog.showModal();
  });

  dialog.addEventListener("click", (event) => {
    if (event.target === dialog || event.target.closest("[data-confirm-no]")) {
      dialog.close();
    } else if (event.target.closest("[data-confirm-yes]") && pending) {
      const { form, submitter } = pending;
      pending.approved = true;
      dialog.close();
      // A poll may have replaced the form while the dialog was open; the
      // detached one cannot submit, so there is nothing left to approve.
      if (form.isConnected) form.requestSubmit(submitter);
      pending = null;
    }
  });
  dialog.addEventListener("close", () => {
    if (!pending?.approved) pending = null;
  });
})();

// Copy buttons. The clipboard API needs HTTPS or localhost; elsewhere fall
// back to copying a temporary selection.
(() => {
  async function copy(text) {
    if (navigator.clipboard) {
      await navigator.clipboard.writeText(text);
      return;
    }
    const area = document.createElement("textarea");
    area.value = text;
    document.body.append(area);
    area.select();
    const copied = document.execCommand("copy");
    area.remove();
    if (!copied) throw new Error("copy refused");
  }

  document.addEventListener("click", async (event) => {
    const button = event.target instanceof Element && event.target.closest("[data-copy]");
    if (!button) return;
    try {
      await copy(button.dataset.copy);
      button.textContent = "Copied";
    } catch {
      button.textContent = "Copy failed";
    }
    setTimeout(() => (button.textContent = "Copy"), 1600);
  });
})();

// Small form helpers.
(() => {
  // Filter bars submit as soon as a choice changes.
  document.addEventListener("change", (event) => {
    event.target.closest?.("form[data-autosubmit]")?.requestSubmit();
  });
  // A field that fails validation inside a collapsed section or another tab
  // would block the submit with nothing to see; reveal it first.
  document.addEventListener(
    "invalid",
    (event) => {
      const fold = event.target.closest("details.fold");
      if (fold) fold.open = true;
      const panel = event.target.closest("[data-panel]:not([data-active])");
      if (panel) location.hash = panel.id;
    },
    true,
  );
})();

// Theme: auto follows the system; boot.js applies a saved choice on load.
(() => {
  const button = document.querySelector("[data-theme-toggle]");
  if (!button) return;
  const root = document.documentElement;
  const order = ["auto", "light", "dark"];
  const current = () => root.dataset.theme ?? "auto";
  const show = () => (button.textContent = `Theme: ${current()}`);

  button.addEventListener("click", () => {
    const next = order[(order.indexOf(current()) + 1) % order.length];
    if (next === "auto") delete root.dataset.theme;
    else root.dataset.theme = next;
    try {
      localStorage.setItem("theme", next);
    } catch {
      /* the choice just won't persist */
    }
    show();
  });
  show();
})();

// A `data-offline` notice shows while polling cannot reach the server, and
// goes away with the first poll that gets through. htmx keeps polling either
// way.
(() => {
  const notice = document.querySelector("[data-offline]");
  if (!notice) return;
  document.addEventListener("htmx:sendError", () => (notice.hidden = false));
  document.addEventListener("htmx:afterOnLoad", () => (notice.hidden = true));
})();

// On a phone the main links are one row that scrolls sideways; bring the
// current page's link into it.
(() => {
  const nav = document.querySelector(".nav-main");
  const current = nav && nav.querySelector("[aria-current]");
  if (!current) return;
  const hidden = current.getBoundingClientRect().right - nav.getBoundingClientRect().right;
  if (hidden > 0) nav.scrollLeft += hidden + 16;
})();
