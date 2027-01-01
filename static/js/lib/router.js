// Hash router hook. Pure parsing lives in route.js.
import { useState, useEffect } from "preact/hooks";
import { parseRoute } from "./route.js";
import { confirmLeave, hasUnsaved, watchForms } from "./unsaved.js";

export { APP_TABS, SETTINGS_SECTIONS, RANGES, DEFAULT_RANGE, RANGE_HOURS, normalizeRange, rangeToHours, pageTitle, parseRoute, pathFor } from "./route.js";

// Set while a route change was already agreed to, so it is not asked twice.
let leaving = false;

function go(path) {
  if (location.hash === path) return;
  leaving = true;
  location.hash = path;
}

// `force` skips the unsaved-changes question, for when the page is gone anyway.
export async function navigate(path, { force = false } = {}) {
  if (location.hash === path) return;
  if (force || (await confirmLeave())) go(path);
}

// Rewrite the current entry (no extra Back step) and still fire hashchange.
export function replaceRoute(path) {
  if (location.hash !== path) location.replace(path);
}

export function useRoute() {
  const [route, setRoute] = useState(() => parseRoute(location.hash));
  useEffect(() => {
    let shown = location.hash;
    const onChange = () => {
      if (!leaving && hasUnsaved()) {
        // Back and Forward cannot be cancelled: put the page on top again and
        // step back to where the user was going once they agree.
        history.pushState(null, "", shown || "#/apps");
        confirmLeave().then((ok) => {
          if (!ok) return;
          leaving = true;
          history.back();
        });
        return;
      }
      leaving = false;
      shown = location.hash;
      setRoute(parseRoute(location.hash));
    };
    const onClick = (e) => {
      if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
      const link = e.target.closest?.('a[href^="#/"]');
      if (!link || link.target || !hasUnsaved()) return;
      e.preventDefault();
      navigate(link.getAttribute("href"));
    };
    const unwatch = watchForms();
    window.addEventListener("hashchange", onChange);
    document.addEventListener("click", onClick);
    return () => {
      unwatch();
      window.removeEventListener("hashchange", onChange);
      document.removeEventListener("click", onClick);
    };
  }, []);
  return route;
}
