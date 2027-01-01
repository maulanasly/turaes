// Guards forms marked `data-unsaved`: leaving the page while one holds edits
// asks first. Selects and toggles give the DOM no usable default to compare
// with, so each form is compared with how it looked when first touched.
import { confirmAction } from "./confirm.js";

const snapshots = new WeakMap();

export function serialize(form) {
  return JSON.stringify([...new FormData(form).entries()].map(([k, v]) => [k, String(v)]));
}

export function hasUnsaved() {
  return [...document.querySelectorAll("form[data-unsaved]")]
    .some((f) => snapshots.has(f) && snapshots.get(f) !== serialize(f));
}

// Call after a successful save. Deferred, so fields the save clears are in.
export function markSaved(form) {
  setTimeout(() => snapshots.set(form, serialize(form)), 0);
}

export async function confirmLeave() {
  if (!hasUnsaved()) return true;
  return confirmAction({
    title: "Leave without saving?",
    body: "Your changes on this page are not saved yet.",
    cancelLabel: "Keep editing",
    confirmLabel: "Leave without saving",
    danger: true,
  });
}

export function watchForms() {
  const remember = (e) => {
    const form = e.target.closest?.("form[data-unsaved]");
    if (form && !snapshots.has(form)) snapshots.set(form, serialize(form));
  };
  const onUnload = (e) => { if (hasUnsaved()) e.preventDefault(); };
  document.addEventListener("pointerdown", remember, true);
  document.addEventListener("focusin", remember, true);
  window.addEventListener("beforeunload", onUnload);
  return () => {
    document.removeEventListener("pointerdown", remember, true);
    document.removeEventListener("focusin", remember, true);
    window.removeEventListener("beforeunload", onUnload);
  };
}
