import { html } from "../lib/html.js";
import { useEffect, useRef } from "preact/hooks";

// Overflow menu on a native <details>, plus what <details> lacks: it closes on
// outside press, on Escape (focus returns to the trigger) and after a choice.
export function ActionMenu({ children }) {
  const ref = useRef(null);

  useEffect(() => {
    const close = (refocus) => {
      const el = ref.current;
      if (!el || !el.open) return;
      el.open = false;
      if (refocus) el.querySelector("summary").focus();
    };
    const onPointer = (e) => { if (ref.current && !ref.current.contains(e.target)) close(false); };
    const onKey = (e) => { if (e.key === "Escape") close(true); };
    document.addEventListener("pointerdown", onPointer);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointer);
      document.removeEventListener("keydown", onKey);
    };
  }, []);

  return html`
    <details class="menu" ref=${ref}>
      <summary class="btn ghost" aria-label="More actions">More</summary>
      <div class="menu-list" onClick=${(e) => { if (e.target.closest("button")) ref.current.open = false; }}>
        ${children}
      </div>
    </details>`;
}
