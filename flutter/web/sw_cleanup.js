(() => {
  const scriptSrc = document.currentScript && 'src' in document.currentScript ? document.currentScript.src : '';
  let buildVersion = '';
  try {
    buildVersion = new URL(scriptSrc, document.baseURI).searchParams.get('v') || '';
  } catch {
    buildVersion = '';
  }
  window.__tcdeskBuildVersion = buildVersion;
  const suffix = buildVersion ? `?v=${encodeURIComponent(buildVersion)}` : '';

  const loadBootstrap = () => {
    const script = document.createElement('script');
    script.src = `flutter_bootstrap.js${suffix}`;
    script.defer = true;
    document.body.appendChild(script);
  };

  const refreshDiskCacheOnce = async () => {
    if (!buildVersion) return;
    const cacheVerKey = 'tcdesk-web-cache-ver';
    try {
      if (localStorage.getItem(cacheVerKey) === buildVersion) return;
    } catch {
      return;
    }
    const urls = [
      'assets/FontManifest.json',
      'assets/AssetManifest.bin.json',
      'assets/AssetManifest.bin',
      'assets/fonts/MaterialIcons-Regular.otf',
      'assets/assets/gestures.ttf',
      'assets/assets/tabbar.ttf',
      'assets/assets/peer_searchbar.ttf',
      'assets/assets/address_book.ttf',
      'canvaskit/canvaskit.js',
      'canvaskit/canvaskit.wasm',
      'canvaskit/chromium/canvaskit.js',
      'canvaskit/chromium/canvaskit.wasm',
    ];
    await Promise.allSettled(urls.map((path) => fetch(path, { cache: 'reload' })));
    try {
      localStorage.setItem(cacheVerKey, buildVersion);
    } catch {
      // Ignore storage restrictions.
    }
  };

  const sw = navigator.serviceWorker;
  const basePath = new URL('.', document.baseURI).pathname;
  const flagKey = 'tcdesk-sw-cleaned';

  (async () => {
    try {
      if (sw && typeof sw.getRegistrations === 'function') {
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
      }
      await refreshDiskCacheOnce();
    } catch {
      // Proceed to bootstrap even if cache/SW inspection fails.
    }
    loadBootstrap();
  })();
})();
