(function connectorWait(check, timeout) {
  return new Promise(resolve => {
    const start = Date.now();
    let stopped = false;
    let pollTimer;
    let deadlineTimer;
    let lastObservation = null;
    const finish = result => {
      if (stopped) return;
      stopped = true;
      clearTimeout(pollTimer);
      clearTimeout(deadlineTimer);
      window.removeEventListener('pagehide', onPageHide);
      resolve({ ...result, elapsed_ms: Date.now() - start, lastObservation });
    };
    const onPageHide = () => finish({ found: false, code: 'observation_failed', error: 'Page navigated while waiting' });
    window.addEventListener('pagehide', onPageHide, { once: true });
    // A longer delay does not fit into a timer, which would then fire at once.
    deadlineTimer = setTimeout(() => finish({ found: false, timeout: true }), Math.min(Math.max(0, timeout), 2 ** 31 - 1));
    const poll = async () => {
      if (stopped) return;
      try {
        const found = !!(await check());
        if (stopped) return;
        lastObservation = found;
        if (found) finish({ found: true });
        else pollTimer = setTimeout(poll, Math.min(100, Math.max(0, timeout - (Date.now() - start))));
      } catch (error) {
        // A Content Security Policy refuses eval with an error of its own kind.
        const code = error && error.name === 'EvalError' ? 'csp_blocks_eval' : 'observation_failed';
        finish({ found: false, code, error: String(error && error.message || error) });
      }
    };
    poll();
  });
})
