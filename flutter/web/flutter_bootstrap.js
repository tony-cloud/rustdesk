{{flutter_js}}
{{flutter_build_config}}

(async () => {
  const status = document.getElementById('startup-status');
  try {
    const runtimeUrl = new URL('js/dist/tcdesk.js', document.baseURI);
    const { runtimeReady } = await import(runtimeUrl);
    await runtimeReady;
    const config = { fontFallbackBaseUrl: new URL('fonts/', document.baseURI).href };
    window.rustdeskLocalFonts = true;
    await new Promise((resolve, reject) => {
      _flutter.loader.load({
        config,
        onEntrypointLoaded: async (initializer) => {
          try {
            const app = await initializer.initializeEngine(config);
            await app.runApp();
            resolve();
          } catch (error) {
            reject(error);
          }
        },
      }).catch(reject);
    });
    status.remove();
  } catch (error) {
    console.error('TcDesk Web startup failed', error);
    status.setAttribute('role', 'alert');
    status.textContent = error?.name === 'WebNetworkConfigError'
      ? 'TcDesk Web could not read its network settings. Ask the administrator to check network.json.'
      : 'TcDesk Web could not start. Reload the page. If the problem continues, check that the web assets are installed and browser storage is available.';
  }
})();
