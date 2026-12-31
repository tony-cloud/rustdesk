{{flutter_js}}
{{flutter_build_config}}

(async () => {
  window.__tcdeskBootstrapStarted = true;
  const startup = document.getElementById('startup');
  const status = document.getElementById('startup-status');

  const report = (stage, label) => {
    const row = document.getElementById(`startup-${stage}`);
    if (!row) return; // A failure in the other task replaced the progress display.
    row.dataset.state = label === 'Ready' ? 'done' : 'active';
    row.querySelector('span').textContent = label;
  };

  const listeners = new AbortController();
  try {
    if (!window.__tcdeskCacheReady) {
      const retry = document.querySelector('#startup-retry button');
      retry.onclick = () => window.location.reload();
      retry.hidden = false;
      throw new Error('Missing sw_cleanup.js');
    }
    if (!(await window.__tcdeskCacheReady)) return;
    report('browser', 'Ready');

    const buildVersion = window.__tcdeskBuildVersion || '';
    const suffix = buildVersion ? `?v=${encodeURIComponent(buildVersion)}` : '';
    if (suffix && _flutter?.buildConfig?.builds) {
      for (const build of _flutter.buildConfig.builds) {
        if (build && typeof build.mainJsPath === 'string' && !build.mainJsPath.includes('?')) {
          build.mainJsPath = `${build.mainJsPath}${suffix}`;
        }
      }
    }
    const config = { fontFallbackBaseUrl: new URL('fonts/', document.baseURI).href };
    window.rustdeskLocalFonts = true;
    const firstFrame = new Promise((resolve) => {
      window.addEventListener('flutter-first-frame', resolve, { once: true, signal: listeners.signal });
    });

    report('runtime', 'Loading…');
    const runtimeUrl = new URL(`js/dist/tcdesk.js${suffix}`, document.baseURI);
    const runtime = import(runtimeUrl).then(async ({ runtimeReady }) => {
      report('runtime', 'Initializing…');
      await runtimeReady;
      report('runtime', 'Ready');
    });

    report('engine', 'Loading…');
    const entrypoint = new Promise((resolve, reject) => {
      // Flutter's callback loader doesn't reject when the entrypoint script fails.
      window.addEventListener('error', (event) => {
        const src = event.filename || event.target?.src;
        if (src && _flutter.buildConfig.builds.some((build) =>
          src === new URL(build.mainJsPath ?? 'main.dart.js', document.baseURI).href)) {
          reject(new Error('Failed to load the Flutter entrypoint'));
        }
      }, { capture: true, signal: listeners.signal });
      _flutter.loader.load({ config, onEntrypointLoaded: resolve }).catch(reject);
    });
    const engine = entrypoint.then(async (initializer) => {
      report('engine', 'Initializing…');
      const app = await initializer.initializeEngine(config);
      report('engine', 'Ready');
      return app;
    });

    const [app] = await Promise.all([engine, runtime]);
    report('frame', 'Rendering…');
    await app.runApp();
    await firstFrame;
    startup.remove();
  } catch (error) {
    console.error('TcDesk Web startup failed', error);
    status.setAttribute('role', 'alert');
    status.textContent = error?.name === 'WebNetworkConfigError'
      ? 'TcDesk Web could not read its network settings. Ask the administrator to check network.json.'
      : 'TcDesk Web could not start. Reload the page. If the problem continues, check that the web assets are installed and browser storage is available.';
  } finally {
    listeners.abort();
  }
})();
