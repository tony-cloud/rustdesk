import { installBridge } from './bridge';
import { loadNetworkDefaults } from './network_defaults';

export const runtimeReady = loadNetworkDefaults(window).then((defaults) => installBridge(window, defaults));
