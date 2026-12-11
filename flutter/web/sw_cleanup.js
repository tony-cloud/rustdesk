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

  const usesChromiumCanvasKit = () => {
    const isBlink = navigator.vendor === 'Google Inc.' || navigator.userAgent.includes('Edg/');
    return (
      isBlink &&
      typeof ImageDecoder !== 'undefined' &&
      typeof Intl !== 'undefined' &&
      typeof Intl.v8BreakIterator !== 'undefined' &&
      typeof Intl.Segmenter !== 'undefined'
    );
  };

  const isLegacyDiskCache = async () => {
    try {
      const res = await fetch('assets/FontManifest.json');
      const server = (res.headers.get('server') || '').toLowerCase();
      const lastModified = res.headers.get('last-modified') || '';
      return server.includes('nginx') || lastModified.includes('2025');
    } catch {
      return false;
    }
  };

  const refreshDiskCacheOnce = async (hadStaleSw) => {
    if (!buildVersion) return;
    const cacheVerKey = 'tcdesk-web-cache-ver';
    try {
      if (!hadStaleSw && localStorage.getItem(cacheVerKey) === buildVersion) return;
    } catch {
      return;
    }
    const needsRefresh = hadStaleSw || (await isLegacyDiskCache());
    if (needsRefresh) {
      const ckDir = usesChromiumCanvasKit() ? 'canvaskit/chromium' : 'canvaskit';
      const urls = [
        'assets/FontManifest.json',
        'assets/AssetManifest.bin.json',
        'assets/AssetManifest.bin',
        'assets/fonts/MaterialIcons-Regular.otf',
        'assets/assets/gestures.ttf',
        'assets/assets/tabbar.ttf',
        'assets/assets/peer_searchbar.ttf',
        'assets/assets/address_book.ttf',
        `${ckDir}/canvaskit.js`,
        `${ckDir}/canvaskit.wasm`,
      ];
      await Promise.allSettled(urls.map((path) => fetch(path, { cache: 'reload' })));
    }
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
    let hadStaleSw = false;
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
          hadStaleSw = true;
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
      await refreshDiskCacheOnce(hadStaleSw);
    } catch {
      // Proceed to bootstrap even if cache/SW inspection fails.
    }
    loadBootstrap();
  })();
})();
