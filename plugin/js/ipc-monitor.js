// Starts the log of this page's IPC calls, or stops it when `token` is null. The page may have
// no capture script yet, or have lost it when it went into the back/forward cache. Without
// `installCapture` it only finds out whether the calls still reach the log.
(async function connectorIpcMonitor(expectedWindow, token, epoch, installCapture) {
  const windowId = window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label;
  if (windowId !== expectedWindow) return { code: 'observation_failed', error: 'Cannot acknowledge IPC monitoring in the requested window', windowId: windowId || null };
  window.__CONNECTOR_MONITOR_PAGE_EPOCH__ ||= epoch;
  const pageEpoch = window.__CONNECTOR_BOOTSTRAP__?.pageEpoch || window.__CONNECTOR_MONITOR_PAGE_EPOCH__;
  const capture = window.__CONNECTOR_CAPTURE__ || installCapture?.(window);
  return { windowId, pageEpoch, ...await (installCapture ? capture.monitor(token) : capture?.checkLog(token)) };
})
