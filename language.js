(() => {
  const storageKey = "homepod-soundbridge.site-language";
  const pages = { en: "index.html", "zh-CN": "zh-CN.html" };
  const supported = (language) => Object.hasOwn(pages, language);
  const url = new URL(location.href);
  const requested = url.searchParams.get("lang");
  let preference;

  try {
    preference = localStorage.getItem(storageKey);
  } catch {
    // The language links also work when storage is blocked.
  }

  if (supported(requested) || requested === "auto") {
    preference = requested;
    try {
      if (requested === "auto") {
        localStorage.removeItem(storageKey);
      } else {
        localStorage.setItem(storageKey, requested);
      }
      url.searchParams.delete("lang");
    } catch {
      // Keep the explicit choice in the URL for reloads without storage.
    }
  }

  function browserLanguage() {
    try {
      const preferred = navigator.languages?.[0] || navigator.language || "";
      return /^zh(?:$|-(?:hans|cn|sg)(?:-|$))/i.test(preferred) ? "zh-CN" : "en";
    } catch {
      return "en";
    }
  }

  const manual = supported(preference);
  const language = manual ? preference : browserLanguage();
  if (language !== document.documentElement.lang) {
    const target = new URL(pages[language], url);
    target.search = url.search;
    target.hash = url.hash;
    location.replace(target);
    return;
  }

  if (url.href !== location.href) {
    try {
      history.replaceState(null, "", url);
    } catch {
      // Some browsers restrict URL changes when previewing a local file.
    }
  }

  if (manual) {
    document.addEventListener("DOMContentLoaded", () => {
      document.querySelector("[data-language-auto]").hidden = false;
    });
  }
})();
