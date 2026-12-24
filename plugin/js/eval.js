// Runs a caller's `execute_js` script with devtools-like semantics and a
// page-side deadline.
// 1. An expression keeps its historical meaning: `return (<script>)`. So does
//    a function or class alone, but not one that is followed by more code.
// 2. Otherwise a statement list that compiles as script code (no top-level
//    `return`/`await`) runs through a block-scoped indirect eval so its value
//    is the last statement's completion value, e.g. `const a = 1; a + 1` is 2.
//    The syntax check compiles without running, so nothing executes twice.
// 3. Otherwise the script is an async function body (`await`, `return`).
//    With no `return` in it, its last top-level statement is returned when
//    it is an expression (`await load(); "x"` is "x"), like devtools, and a
//    trailing block, try/catch/finally or if/else yields the value of its
//    last statement the way sync code would. Functions may be declared below.
// `source` may instead be a function the plugin compiled natively (a CSP
// without 'unsafe-eval' blocks the string forms); it is run as is.
// Without a deadline nothing runs: the compiled script is returned as a
// function, for a caller that runs it more than once.
// A promise still pending at the deadline rejects with `timeoutMark` so the
// bridge reports a clear timeout instead of a transport timeout with an
// unknown outcome, but only while the effect monitor proves no IPC/network
// effect started. Once an effect may have started (or no monitor is present)
// the promise is left pending: the bridge deadline then reports
// outcome_unknown and a late result can still settle the quarantine.
// `endsAt` is that deadline on the clock. A page that the system holds back may
// get here only then: a caller that gave up must not have its script run.
(function connectorEval(source, deadlineMs, timeoutMark, endsAt) {
  'use strict';
  const fx = typeof window !== 'undefined' ? window.__CONNECTOR_EFFECTS__ : undefined;
  const mark = fx ? fx.mark() : 0;
  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
  const compiles = code => { try { new AsyncFunction(code); return true; } catch (_) { return false; } };
  const DECLARATION = /^(?:(?:async\s+)?function|class)\b/;
  const compileExpression = text => {
    // `function f() {}` and `[1].map(f)` on the next line would become an index
    // into the function if the whole were read as an expression.
    if (DECLARATION.test(text.replace(/^(?:\s|\/\/.*|\/\*[^]*?\*\/)+/, '')) && returningLastStatement(text)) return null;
    try { return new AsyncFunction('return (' + text + '\n)'); } catch (error) {
      if (!(error instanceof SyntaxError)) throw error;
      return null;
    }
  };
  let run;
  const expression = typeof source === 'function' ? source : compileExpression(source);
  if (expression) run = () => expression();
  else {
    let statements = false;
    try {
      // Class static blocks reject top-level return/await like script code.
      new Function('(class{static{\n' + source + '\n}})');
      statements = true;
    } catch (_) {}
    if (statements) {
      run = () => (0, eval)('{\n' + source + '\n}');
    } else {
      const body = new AsyncFunction(source);
      const last = returningLastStatement(source);
      run = last ? () => last() : () => body();
    }
  }
  // Compiles the body with its last top-level statement turned into a
  // `return`, so an async body keeps sync completion-value semantics: an
  // expression becomes `return (expr)`, and a trailing block, `try`/`catch`
  // (`finally` keeps its own value out, like sync code) or `if`/`else` gets
  // the same rewrite on the last statement of each branch (gfit 0.17.7:
  // `try { await x; "v" } catch (e) {}` returned null). Null when the body
  // has a top-level `return`, ends in anything else, such as a loop, or
  // nothing parses. Nothing runs here.
  function returningLastStatement(src) {
    const ident = (ch) => /[\w$\u0080-\uffff]/.test(ch || '');
    // Where each comment, string, template and regular expression of a text
    // ends, by its start. Texts are read from their start because only the
    // code before a `/` tells whether it divides.
    const read = new Map();
    function tokenEnds(text) {
      if (read.has(text)) return read.get(text);
      const ends = new Map();
      read.set(text, ends);
      // Index past the flags of the regular expression at i, or -1.
      const regexEnd = (i) => {
        for (let set = false, j = i + 1; j < text.length && text[j] !== '\n'; j++) {
          if (text[j] === '\\') j++;
          else if (text[j] === '[') set = true;
          else if (text[j] === ']') set = false;
          else if (text[j] === '/' && !set) {
            do j++; while (ident(text[j]));
            return j;
          }
        }
        return -1;
      };
      // Reads code from i to the end, or past the `}` that closes a `${`.
      const readCode = (i, inTemplate) => {
        let value = false; // the code so far ends a value, so a `/` divides it
        let head = false; // the last word takes a `(...)` before its statement
        let depth = 0;
        const parens = [];
        while (i < text.length) {
          const from = i;
          const c = text[i];
          if (/\s/.test(c)) { i++; continue; }
          if (c === '/' && (text[i + 1] === '/' || text[i + 1] === '*')) {
            const e = text[i + 1] === '/' ? text.indexOf('\n', i) : text.indexOf('*/', i + 2);
            i = e < 0 ? text.length : text[from + 1] === '/' ? e : e + 2;
            ends.set(from, i);
            continue;
          }
          const regex = c === '/' && !value ? regexEnd(i) : -1;
          if (regex >= 0 || c === '"' || c === "'" || c === '`') {
            if (regex >= 0) i = regex;
            else if (c === '`') {
              i++;
              while (i < text.length && text[i] !== '`') {
                if (text[i] === '$' && text[i + 1] === '{') i = readCode(i + 2, true);
                else i += text[i] === '\\' ? 2 : 1;
              }
              i++;
            } else {
              i++;
              while (i < text.length && text[i] !== c && text[i] !== '\n') i += text[i] === '\\' ? 2 : 1;
              i++;
            }
            ends.set(from, i);
            value = true;
          } else if (ident(c)) {
            while (ident(text[i])) i++;
            const word = text[from - 1] === '.' ? '' : text.slice(from, i);
            value = !/^(return|typeof|instanceof|in|of|new|delete|void|throw|case|do|else|await|yield)$/.test(word);
            head = /^(if|while|for|with)$/.test(word);
            continue;
          } else if ((c === '+' || c === '-') && text[i + 1] === c) {
            i += 2; // `a++ / 2` divides, `++/re/.lastIndex` does not
          } else {
            if (c === '(') parens.push(head);
            if (c === '{') depth++;
            if (c === '}' && --depth < 0 && inTemplate) return i + 1;
            value = c === ']' || (c === ')' && !parens.pop());
            i++;
          }
          head = false;
        }
        return i;
      };
      readCode(0, false);
      return ends;
    }
    // Index just past the string, template or regular expression starting at
    // i, or -1.
    const skipToken = (text, i) => tokenEnds(text).get(i) ?? -1;
    // A comment would hide where a statement starts or ends.
    function withoutComments(text) {
      let out = '';
      for (let i = 0; i < text.length;) {
        const e = tokenEnds(text).get(i) ?? i + 1;
        const token = text.slice(i, e);
        out += !/^\/[/*]/.test(token) ? token : token.includes('\n') ? '\n' : ' ';
        i = e;
      }
      return out;
    }
    // Index of the bracket closing the one at `open`, or -1.
    function closeOf(text, open) {
      let depth = 0;
      for (let i = open; i < text.length;) {
        const skipped = skipToken(text, i);
        if (skipped >= 0) { i = skipped; continue; }
        const c = text[i];
        if (c === '(' || c === '[' || c === '{') depth++;
        else if ((c === ')' || c === ']' || c === '}') && --depth === 0) return i;
        i++;
      }
      return -1;
    }
    // Top-level statement boundaries (start, `;`, a newline ASI may end a
    // statement at, or a closing `}`); null when there is a top-level return.
    function boundaries(text) {
      const cuts = [0];
      for (let i = 0; i < text.length;) {
        const skipped = skipToken(text, i);
        if (skipped >= 0) { i = skipped; continue; }
        const c = text[i];
        if (c === '(' || c === '[' || c === '{') {
          const e = closeOf(text, i);
          if (e < 0) return null;
          i = e + 1;
          if (c === '{') cuts.push(i);
          continue;
        }
        if (c === ';' || c === '\n') cuts.push(i + 1);
        else if (!ident(text[i - 1]) && text[i - 1] !== '.' && text.startsWith('return', i) && !ident(text[i + 6])) return null;
        i++;
      }
      return cuts;
    }
    // Compiles behind a text only if a new statement starts there: after a
    // value the slash divides, and `(?:)` is nothing to divide by.
    const NEW_STATEMENT = '\n/(?:)/.x';
    function returningList(text) {
      const cuts = boundaries(text);
      if (!cuts) return null;
      for (let k = cuts.length - 1; k >= 0; k--) {
        const head = text.slice(0, cuts[k]);
        const tail = text.slice(cuts[k]).replace(/[\s;]+$/, '').trim();
        // What follows `for (...)`, `else`, `let` or a label belongs to it: the
        // last statement starts where the head is complete on its own.
        if (!tail || /^(in|instanceof|else|finally)\b/.test(tail) || /\blet\s*$/.test(head) || !compiles(head)) continue;
        // After a newline or `}` a tail that could continue the expression
        // before it is split off only where that surely has ended.
        if (k > 0 && text[cuts[k] - 1] !== ';' && /^([([`+\-*/%.,?:=<>&|^]|!=)/.test(tail) && !compiles(head + NEW_STATEMENT)) continue;
        if (DECLARATION.test(tail)) {
          // Below a `return` a function still exists, but a class does not.
          const above = tail.startsWith('class') ? null : returningList(head);
          return above && above + '\n' + tail;
        }
        const statement = returningStatement(tail);
        const code = head + '\n' + statement;
        return statement !== null && compiles(code) ? code : null;
      }
      return null;
    }
    const returningBody = (inner) => '{' + (returningList(inner) ?? inner) + '\n}';
    function returningStatement(stmt) {
      if (!/^(try\b|if\b|\{)/.test(stmt)) return 'return (' + stmt + '\n);';
      let i = 0;
      const ws = () => { while (/\s/.test(stmt[i] || '')) i++; };
      const keyword = (word) => stmt.startsWith(word, i) && !ident(stmt[i + word.length]);
      const block = () => {
        if (stmt[i] !== '{') return null;
        const e = closeOf(stmt, i);
        if (e < 0) return null;
        const inner = stmt.slice(i + 1, e);
        i = e + 1;
        ws();
        return inner;
      };
      if (stmt[0] === '{') {
        const inner = block();
        return inner !== null && i >= stmt.length ? returningBody(inner) : null;
      }
      if (keyword('try')) {
        i += 3;
        ws();
        const tried = block();
        if (tried === null) return null;
        let out = 'try ' + returningBody(tried);
        if (keyword('catch')) {
          i += 5;
          ws();
          let param = '';
          if (stmt[i] === '(') {
            const e = closeOf(stmt, i);
            if (e < 0) return null;
            param = stmt.slice(i, e + 1);
            i = e + 1;
            ws();
          }
          const caught = block();
          if (caught === null) return null;
          out += ' catch ' + param + returningBody(caught);
        }
        if (keyword('finally')) {
          i += 7;
          ws();
          const finalizer = block();
          if (finalizer === null) return null;
          out += ' finally {' + finalizer + '}';
        }
        return i >= stmt.length ? out : null;
      }
      i += 2;
      ws();
      if (stmt[i] !== '(') return null;
      const e = closeOf(stmt, i);
      if (e < 0) return null;
      const test = 'if ' + stmt.slice(i, e + 1);
      const rest = stmt.slice(e + 1);
      // A line below may be a statement of its own that ASI starts there, and
      // `{} else if (1) {}` would be complete with the `else` behind it.
      const single = (text) => compiles(text) && compiles('if (0)\n' + text + '\nelse;');
      if (single(rest)) return test + returningBody(rest);
      // Behind an `else` that belongs to an inner `if` there is another one.
      for (const cut of boundaries(rest)) {
        const alternate = /^\s*else\b([^]*)/.exec(rest.slice(cut))?.[1];
        if (alternate && single(alternate)) return test + returningBody(rest.slice(0, cut)) + ' else ' + returningBody(alternate);
      }
      return null;
    }
    const code = returningList(withoutComments(src));
    return code === null ? null : new AsyncFunction(code);
  }
  if (deadlineMs === undefined) return run;
  const now = (typeof window !== 'undefined' && window.__CONNECTOR_BOOTSTRAP__?.now) || Date.now;
  const left = endsAt === undefined ? deadlineMs : Math.min(deadlineMs, endsAt - now());
  if (left <= 0) return Promise.reject(new Error(timeoutMark + ': the page got to the script only when its time was up, so it did not run'));
  let timer;
  const deadline = new Promise((_, reject) => {
    timer = setTimeout(() => {
      if (fx && fx.unchangedSince(mark)) {
        reject(new Error(timeoutMark + ': script still pending after ' + deadlineMs + ' ms'));
      }
    }, left);
  });
  return Promise.race([Promise.resolve().then(run), deadline]).finally(() => clearTimeout(timer));
})
