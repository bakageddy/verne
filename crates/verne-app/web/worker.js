// The Web Worker: the app's module, which serves the protocol here instead of the interface.
import init from './app/verne-app.js';
init({ module_or_path: './app/verne-app_bg.wasm' });
