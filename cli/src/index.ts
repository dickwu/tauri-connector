#!/usr/bin/env node

import { printWarnings, sendOrExit } from './connector.ts'

const window_id = 'main'

function fail(message: string): never {
  console.error(message)
  process.exit(1)
}

function print(value: unknown): void {
  console.log(typeof value === 'string' ? value : JSON.stringify(value, null, 2))
}

/** Take `--name value` pairs out of `args`; what is left is positional. */
function parseFlags(args: string[], names: Record<string, string>): { flags: Record<string, string>; rest: string[] } {
  const flags: Record<string, string> = {}
  const rest: string[] = []
  for (let i = 0; i < args.length; i++) {
    const name = names[args[i]]
    if (!name) rest.push(args[i])
    else if (args[i + 1] === undefined) fail(`${args[i]} needs a value`)
    else flags[name] = args[++i]
  }
  return { flags, rest }
}

function toNumber(text: string): number {
  const value = Number(text)
  return Number.isFinite(value) ? value : fail(`Not a number: ${text}`)
}

// ============ Commands ============

async function cmdSnapshot(args: string[]): Promise<void> {
  const interactive = args.includes('-i') || args.includes('--interactive')
  const compact = args.includes('-c') || args.includes('--compact')
  const { flags } = parseFlags(args, { '-d': 'depth', '--depth': 'depth', '-s': 'selector', '--selector': 'selector' })

  const result = await sendOrExit({
    type: 'dom_snapshot',
    mode: 'ai',
    selector: flags.selector,
    max_depth: flags.depth && toNumber(flags.depth),
    include_refs: false,
    window_id,
  }) as { snapshot: string; refs?: object; meta?: { refCount?: number } }

  const lines = result.snapshot.split('\n').filter((line) => {
    // Headers and rows such as "N more", "[subtree: ...]" or a virtual list say what is missing, so no filter drops them.
    const element = /^\s*- (?!\[|\.\.\.|.*virtual-scroll)/.test(line)
    if (!element || line.includes('ref=')) return true
    return !interactive && (!compact || line.includes('"'))
  })
  console.log(lines.join('\n'))
  console.error(`\n${result.meta?.refCount ?? Object.keys(result.refs ?? {}).length} refs captured`)
}

/** Commands that act on one element, and the plugin's name for the action. */
const ACTIONS: Record<string, string> = {
  click: 'click',
  dblclick: 'double-click',
  hover: 'hover',
  focus: 'focus',
  check: 'check',
  uncheck: 'uncheck',
  scrollintoview: 'scroll-into-view',
}

async function cmdAct(command: string, [target]: string[]): Promise<void> {
  if (!target) fail(`Usage: ${command} <@ref|selector>`)
  print(await sendOrExit({ type: 'interact', action: ACTIONS[command], selector: target, window_id }))
}

async function cmdInput(action: 'fill' | 'type', [target, ...words]: string[]): Promise<void> {
  if (!target || words.length === 0) fail(`Usage: ${action} <@ref|selector> <text>`)
  print(await sendOrExit({ type: 'keyboard', action, selector: target, text: words.join(' '), window_id }))
}

async function cmdPress([key]: string[]): Promise<void> {
  if (!key) fail('Usage: press <key>')
  print(await sendOrExit({ type: 'keyboard', action: 'press', key, window_id }))
}

async function cmdSelect([target, ...values]: string[]): Promise<void> {
  if (!target || values.length === 0) fail('Usage: select <@ref|selector> <value...>')
  for (const value of values) {
    print(await sendOrExit({ type: 'interact', action: 'select', selector: target, value, window_id }))
  }
}

async function cmdScroll(args: string[]): Promise<void> {
  const { flags, rest: [direction = 'down', amount = '300'] } = parseFlags(args, { '--selector': 'selector' })
  if (!['up', 'down', 'left', 'right'].includes(direction)) {
    fail('Usage: scroll [up|down|left|right] [amount] [--selector <@ref|selector>]')
  }
  print(await sendOrExit({
    type: 'interact',
    action: 'scroll',
    direction,
    distance: toNumber(amount),
    selector: flags.selector,
    window_id,
  }))
}

/** Page expressions for `get`, evaluated with the element as `el`. */
const READERS: Record<string, string> = {
  text: 'el.textContent.trim()',
  html: 'el.innerHTML',
  value: `el.value ?? el.getAttribute('aria-valuenow') ?? ''`,
  box: '(({ x, y, width, height }) => ({ x, y, width, height }))(el.getBoundingClientRect())',
}

async function read(script: string): Promise<unknown> {
  return sendOrExit({ type: 'execute_js', script, read_only: true, window_id })
}

/** A page expression for the element a snapshot ref or a CSS selector names. */
async function elementExpression(target: string): Promise<string> {
  const ref = /^(?:@|ref=)?(e\d+)$/.exec(target)?.[1]
  if (!ref) return `document.querySelector(${JSON.stringify(target)})`
  const { refs } = await sendOrExit({ type: 'get_cached_dom', max_chars: 1, window_id }) as {
    refs?: Record<string, { identity?: string; semanticVersion?: string; pageEpoch?: string }>
  }
  const entry = refs?.[ref]
  if (!entry?.identity) fail(`Unknown ref: ${target}. Run 'snapshot' first.`)
  const { identity, semanticVersion, pageEpoch } = entry
  return `window.__CONNECTOR_SEMANTIC__?.resolveRef(${JSON.stringify(identity)}, ${JSON.stringify({ semanticVersion, pageEpoch })})`
}

async function cmdGet([prop, target, name]: string[]): Promise<void> {
  if (prop === 'title') return print(await read('document.title'))
  if (prop === 'url') return print(await read('location.href'))
  if (!target || (prop === 'attr' && !name)) {
    fail('Usage: get <title|url> | get <text|html|value|box|styles> <@ref|selector> | get attr <@ref|selector> <name> | get count <selector>')
  }
  if (prop === 'count') return print(await read(`document.querySelectorAll(${JSON.stringify(target)}).length`))
  if (prop === 'styles') {
    const { styles } = await sendOrExit({ type: 'get_styles', selector: target, window_id }) as { styles: object }
    return print(styles)
  }
  const reader = prop === 'attr' ? `el.getAttribute(${JSON.stringify(name)})` : READERS[prop]
  if (!reader) fail(`Unknown property: ${prop}`)
  print(await read(`(() => {
    const el = ${await elementExpression(target)};
    if (!el) throw new Error(${JSON.stringify(`Element not found: ${target}`)});
    return ${reader};
  })()`))
}

async function cmdWait(args: string[]): Promise<void> {
  const { flags, rest } = parseFlags(args, { '--text': 'text', '--timeout': 'timeout' })
  const milliseconds = rest.find((arg) => /^\d+$/.test(arg))
  const selector = rest.find((arg) => arg !== milliseconds)
  if (!selector && !flags.text) {
    if (!milliseconds) fail('Usage: wait <selector|ms> | wait --text <text> [--timeout <ms>]')
    await new Promise((resolve) => setTimeout(resolve, Number(milliseconds)))
    return
  }
  const timeout = toNumber(flags.timeout ?? milliseconds ?? '5000')
  print(await sendOrExit({ type: 'wait_for', selector, text: flags.text, timeout, window_id }))
}

async function cmdEval(args: string[]): Promise<void> {
  if (args.length === 0) fail('Usage: eval <js-expression>')
  print(await sendOrExit({ type: 'execute_js', script: args.join(' '), window_id }))
}

async function cmdLogs(args: string[]): Promise<void> {
  const { flags } = parseFlags(args, { '-n': 'lines', '--lines': 'lines', '-f': 'filter', '--filter': 'filter' })
  const result = await sendOrExit({
    type: 'console_logs',
    lines: toNumber(flags.lines ?? '20'),
    filter: flags.filter,
    window_id,
  }) as { logs: Array<{ level: string; message: string; timestamp: number }> }
  printWarnings(result)
  for (const { level, message, timestamp } of result.logs) {
    console.log(`${new Date(timestamp).toLocaleTimeString()} ${level.toUpperCase().padEnd(5)} ${message}`)
  }
}

// ============ Help ============

function printHelp(): void {
  console.log(`
tauri-connector CLI - interact with Tauri apps

USAGE:
  tauri-connector <command> [args...]

CONNECTION:
  Finds the app through \${TAURI_CONNECTOR_HOST}:\${TAURI_CONNECTOR_PORT}, the .connector.json
  a running app leaves near the current directory, or the only app on ports 9555-9655

SNAPSHOT:
  snapshot [-i] [-c] [-d N] [-s "#selector"]
    Take DOM snapshot with ref IDs. Flags:
      -i  Interactive only (elements with refs)
      -c  Compact (remove structural wrappers)
      -d  Max depth
      -s  Scope to CSS selector

INTERACTIONS (use @eN refs from snapshot):
  click <@ref|selector>              Click an element
  dblclick <@ref|selector>           Double-click
  hover <@ref|selector>              Hover over element
  focus <@ref|selector>              Focus an element
  fill <@ref|selector> <text>        Clear and fill input
  type <@ref|selector> <text>        Type text character by character
  check <@ref|selector>              Check checkbox
  uncheck <@ref|selector>            Uncheck checkbox
  select <@ref|selector> <val...>    Select option(s)
  scrollintoview <@ref|selector>     Scroll element into view

KEYBOARD:
  press <key>                        Press a key (Enter, Tab, Escape, Meta+z, etc.)

SCROLL:
  scroll [up|down|left|right] [amount] [--selector <sel>]

GETTERS:
  get title                          Page title
  get url                            Current URL
  get text <@ref|selector>           Text content
  get html <@ref|selector>           Inner HTML
  get value <@ref|selector>          Input value
  get attr <@ref|selector> <name>    Attribute value
  get box <@ref|selector>            Bounding box
  get styles <@ref|selector>         Computed styles
  get count <selector>               Element count

WAIT:
  wait <selector>                    Wait for element
  wait <ms>                          Wait for duration
  wait --text "Success"              Wait for text

OTHER:
  eval <js-expression>               Execute JavaScript
  logs [-n 20] [-f "filter"]         Console logs
  state                              App metadata
  windows                            List windows
  help                               This help

EXAMPLES:
  tauri-connector snapshot
  tauri-connector snapshot -i -c
  tauri-connector click @e7
  tauri-connector fill @e5 "user@example.com"
  tauri-connector get text @e4
  tauri-connector press Enter
  tauri-connector eval "document.title"
`)
}

// ============ Main ============

const commands: Record<string, (args: string[]) => Promise<void>> = {
  snapshot: cmdSnapshot,
  ...Object.fromEntries(Object.keys(ACTIONS).map((name) => [name, (args: string[]) => cmdAct(name, args)])),
  fill: (args) => cmdInput('fill', args),
  type: (args) => cmdInput('type', args),
  select: cmdSelect,
  scroll: cmdScroll,
  press: cmdPress,
  key: cmdPress,
  get: cmdGet,
  wait: cmdWait,
  eval: cmdEval,
  logs: cmdLogs,
  state: async () => print(await sendOrExit({ type: 'backend_state' })),
  windows: async () => print(await sendOrExit({ type: 'window_list' })),
}

const [command = 'help', ...commandArgs] = process.argv.slice(2)
if (['help', '--help', '-h'].includes(command)) printHelp()
else if (Object.hasOwn(commands, command)) await commands[command](commandArgs)
else fail(`Unknown command: ${command}. Run 'tauri-connector help' for usage.`)
