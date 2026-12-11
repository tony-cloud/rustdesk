(() => {
  const loadBootstrap = () => {
    const script = document.createElement('script');
    script.src = 'flutter_bootstrap.js';
    script.defer = true;
    document.body.appendChild(script);
  };

  const sw = navigator.serviceWorker;
  if (!sw || typeof sw.getRegistrations !== 'function') {
    loadBootstrap();
    return;
  }

  const basePath = new URL('.', document.baseURI).pathname;
  const flagKey = 'tcdesk-sw-cleaned';

  (async () => {
    try {
      const regs = await sw.getRegistrations();
      const matching = regs.filter((reg) => {
        try {
          const scopePath = new URL(reg.scope).pathname;
          return scopePath === basePath || basePath.startsWith(scopePath);
        } catch {
          return false;
        }
      });
      const hadController = !!sw.controller;
      if (matching.length > 0) {
        await Promise.all(matching.map((reg) => reg.unregister().catch(() => false)));
        if (typeof caches !== 'undefined' && typeof caches.keys === 'function') {
          const keys = await caches.keys();
          await Promise.all(
            keys
              .filter((k) => k.startsWith('flutter-') || k.includes('workbox') || k.includes('rustdesk'))
              .map((k) => caches.delete(k).catch(() => false)),
          );
        }
        let alreadyReloaded = false;
        try {
          alreadyReloaded = sessionStorage.getItem(flagKey) === '1';
        } catch {
          // Ignore storage restrictions.
        }
        if (hadController && !alreadyReloaded) {
          try {
            sessionStorage.setItem(flagKey, '1');
          } catch {
            // Ignore storage restrictions.
          }
          window.location.reload();
          return;
        }
      }
      try {
        sessionStorage.removeItem(flagKey);
      } catch {
        // Ignore storage restrictions.
      }
    } catch {
      // Proceed to bootstrap even if SW inspection fails.
    }
    loadBootstrap();
  })();
})();
