const storageKey = "tempo-v2-appearance";

function readAppearance(key) {
  try {
    return window.localStorage.getItem(key) === "dark" ? "dark" : "light";
  } catch {
    return "light";
  }
}

// Both entry pages read the same value synchronously before loading the stylesheet.
export const appearanceBootstrap =
  `document.documentElement.dataset.appearance = (${readAppearance.toString()})(${JSON.stringify(storageKey)});`;

export function createAppearance() {
  let current = readAppearance(storageKey);
  const listeners = new Set();
  function apply(value) {
    document.documentElement.dataset.appearance = value;
    if (current === value) return;
    current = value;
    for (const listener of listeners) listener();
  }
  return {
    get: () => current,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    save(value) {
      if (value !== "light" && value !== "dark") throw new Error("Choose a valid appearance.");
      try {
        window.localStorage.setItem(storageKey, value);
      } catch {
        throw new Error("The browser couldn’t save your appearance preference.");
      }
      apply(value);
    },
    watchSavedPreference() {
      function refresh(event) {
        if (event.storageArea === window.localStorage && (event.key === storageKey || event.key === null)) {
          apply(readAppearance(storageKey));
        }
      }
      window.addEventListener("storage", refresh);
      apply(readAppearance(storageKey));
      return () => window.removeEventListener("storage", refresh);
    },
  };
}
