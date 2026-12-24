import type { Message } from './connector.ts'

type Schema = Record<string, unknown>

interface ToolSpec {
  description: string
  /** The WebSocket command this tool forwards to, with defaults the arguments override. */
  command: Message
  properties: Record<string, Schema>
  required?: string[]
}

/** A 4 MiB image block in base64, which common MCP clients still accept. */
const MCP_IMAGE_MAX_BYTES = 3 * 1024 * 1024

const string: Schema = { type: 'string' }
const number: Schema = { type: 'number' }
const boolean: Schema = { type: 'boolean' }
const strings: Schema = { type: 'array', items: string }
const oneOf = (...values: string[]): Schema => ({ type: 'string', enum: values })
const describe = (schema: Schema, description: string): Schema => ({ ...schema, description })

const windowId = describe(string, 'Window label (default main)')
const target = describe(string, 'CSS selector or snapshot ref (@e3)')
const strategy = oneOf('css', 'xpath', 'text')
const snapshotMode = oneOf('ai', 'accessibility', 'structure')
const mark = describe(string, 'Only entries after this debug mark')
const since = describe(number, 'Only entries after this epoch ms')

/** Arguments whose command field has a name of its own. */
const FIELDS: Record<string, string> = { fn: 'function', type: 'mode' }

/**
 * Every tool is one plugin command. Other arguments are forwarded under their snake_case names,
 * so a new plugin field only needs a property here.
 */
const TOOLS: Record<string, ToolSpec> = {
  webview_execute_js: {
    description: 'Execute JavaScript in the Tauri webview: an expression, statements, or an async body using return/await',
    command: { type: 'execute_js' },
    properties: {
      script: string,
      windowId,
      timeoutMs: describe(number, 'Page-side deadline in ms (default 30000, at most 600000)'),
      readOnly: describe(boolean, 'Assert that the script only reads, so a timeout holds no resources'),
    },
    required: ['script'],
  },
  webview_screenshot: {
    description: 'Take a screenshot of a Tauri window or of one element',
    command: { type: 'screenshot', max_bytes: MCP_IMAGE_MAX_BYTES },
    properties: {
      format: oneOf('png', 'jpeg', 'jpg', 'webp'),
      quality: describe(number, '1-100 (default 80)'),
      maxWidth: number,
      maxBytes: describe(number, `Largest image to return (default ${MCP_IMAGE_MAX_BYTES}); a bigger one is scaled down`),
      selector: target,
      annotate: describe(boolean, 'Label the refs of the latest ai snapshot and those shown since'),
      save: describe(boolean, 'Keep the image as a file of the app, listed by its path'),
      outputDir: describe(string, 'Folder on the machine of the app to save to'),
      nameHint: describe(string, 'Start of the file name'),
      windowId,
    },
  },
  webview_dom_snapshot: {
    description: 'Get a structured DOM snapshot. Mode ai (default) gives elements @eN refs to interact with',
    command: { type: 'dom_snapshot', include_refs: false },
    properties: {
      mode: snapshotMode,
      type: describe(snapshotMode, 'Older name of mode'),
      selector: describe(string, 'CSS selector to scope the snapshot to'),
      maxDepth: number,
      maxElements: number,
      maxTokens: describe(number, 'Token budget for the inline result (default 4000, 0 = unlimited)'),
      noSplit: boolean,
      reactEnrich: boolean,
      followPortals: boolean,
      shadowDom: boolean,
      includeRefs: describe(boolean, 'Return the ref table as well'),
      timeBudgetMs: describe(number, 'How long the page may walk the DOM (default 1000, at most 10000)'),
      windowId,
    },
  },
  get_cached_dom: {
    description: 'Get the DOM snapshot the app cached last. Cheaper than webview_dom_snapshot, but possibly stale',
    command: { type: 'get_cached_dom' },
    properties: {
      maxChars: describe(number, 'Longest text or HTML field to return (default 20000)'),
      includeHtml: boolean,
      windowId,
    },
  },
  webview_find_element: {
    description: 'Find elements by CSS selector, XPath, text or regex',
    command: { type: 'find_element' },
    properties: {
      selector: string,
      strategy: oneOf('css', 'xpath', 'text', 'regex'),
      target: describe(oneOf('text', 'class', 'id', 'attr', 'all'), 'What a regex matches against'),
      limit: describe(number, 'Most matches to return (default 20)'),
      windowId,
    },
    required: ['selector'],
  },
  webview_get_styles: {
    description: 'Get computed CSS styles for an element',
    command: { type: 'get_styles' },
    properties: { selector: target, properties: strings, windowId },
    required: ['selector'],
  },
  webview_interact: {
    description:
      'Perform a gesture on an element. hover-off fires the leave events that dismiss dropdowns and tooltips; ' +
      'select takes an option value or label; drag takes a target element or coordinates',
    command: { type: 'interact' },
    properties: {
      action: oneOf(
        'click', 'double-click', 'dblclick', 'focus', 'hover', 'hover-off', 'scroll', 'scroll-into-view',
        'check', 'uncheck', 'select', 'drag',
      ),
      selector: target,
      strategy,
      x: number,
      y: number,
      direction: oneOf('up', 'down', 'left', 'right'),
      distance: number,
      value: describe(string, 'Option value or label for select'),
      targetSelector: string,
      targetX: number,
      targetY: number,
      steps: number,
      durationMs: number,
      dragStrategy: oneOf('auto', 'pointer', 'html5dnd'),
      windowId,
    },
    required: ['action'],
  },
  webview_keyboard: {
    description: 'Type text, replace the value of a field (fill) or press a key such as Enter or Meta+z',
    command: { type: 'keyboard' },
    properties: {
      action: oneOf('type', 'press', 'fill'),
      selector: describe(target, 'Focus this first: CSS selector or snapshot ref (@e3). Required for fill'),
      text: string,
      key: string,
      modifiers: { type: 'array', items: oneOf('ctrl', 'shift', 'alt', 'meta') },
      windowId,
    },
    required: ['action'],
  },
  webview_wait_for: {
    description: 'Wait for an element, text, URL, load state or JavaScript condition',
    command: { type: 'wait_for' },
    properties: {
      selector: string,
      strategy,
      text: string,
      url: describe(string, 'Glob matched against location.href'),
      loadState: oneOf('domcontentloaded', 'load'),
      fn: describe(string, 'JavaScript evaluated until it is truthy'),
      state: oneOf('attached', 'detached', 'visible', 'hidden', 'enabled', 'editable'),
      timeout: describe(number, 'ms (default 5000)'),
      windowId,
    },
  },
  webview_get_pointed_element: {
    description: 'Get metadata for the element the user Alt+Shift+Clicked',
    command: { type: 'get_pointed_element' },
    properties: { windowId },
  },
  manage_window: {
    description: 'List windows, get window info, resize a window, or focus it (unminimize, show and focus natively)',
    command: {},
    properties: { action: oneOf('list', 'info', 'resize', 'focus'), windowId, width: number, height: number },
    required: ['action'],
  },
  ipc_get_backend_state: {
    description: 'Get Tauri app metadata, version, environment, and window info',
    command: { type: 'backend_state' },
    properties: {},
  },
  ipc_execute_command: {
    description: 'Execute any Tauri IPC command via invoke()',
    command: { type: 'ipc_execute_command' },
    properties: {
      command: string,
      args: { type: 'object' },
      timeoutMs: describe(number, 'How long to wait for the command (default 15000, at most 600000)'),
      windowId,
    },
    required: ['command'],
  },
  ipc_monitor: {
    description: 'Start or stop IPC monitoring to capture invoke() calls',
    command: { type: 'ipc_monitor' },
    properties: { action: oneOf('start', 'stop'), windowId },
    required: ['action'],
  },
  ipc_get_captured: {
    description: 'Retrieve captured IPC traffic (requires monitoring to be started)',
    command: { type: 'ipc_get_captured' },
    properties: {
      filter: describe(string, 'Substring of the command name'),
      pattern: describe(string, 'Regex on the whole entry'),
      limit: number,
      since,
      sinceMark: mark,
    },
  },
  ipc_emit_event: {
    description: 'Emit a custom Tauri event for testing event handlers',
    command: { type: 'ipc_emit_event' },
    properties: { eventName: string, payload: {} },
    required: ['eventName'],
  },
  read_logs: {
    description: 'Read captured console logs from the webview',
    command: { type: 'console_logs' },
    properties: {
      lines: describe(number, 'Most entries to return (default 50)'),
      filter: string,
      level: describe(string, 'Comma-separated: error, warn, info, log, debug'),
      pattern: describe(string, 'Regex on the message'),
      sinceMark: mark,
      windowId,
    },
  },
}

/** The `tools/list` entries. */
export const tools = Object.entries(TOOLS).map(([name, { description, properties, required = [] }]) => ({
  name,
  description,
  inputSchema: { type: 'object' as const, properties, required, additionalProperties: false },
}))

/** The plugin command for a tool call. Throws when the arguments do not fit the tool. */
export function toCommand(name: string, args: Record<string, unknown>): Message {
  if (!Object.hasOwn(TOOLS, name)) throw new Error(`Unknown tool: ${name}`)
  const { command, properties, required = [] } = TOOLS[name]
  const given = Object.entries(args).filter(([, value]) => value != null)
  const unknown = given.map(([key]) => key).filter((key) => !Object.hasOwn(properties, key))
  if (unknown.length > 0) {
    throw new Error(`${name} has no argument ${unknown.join(', ')}. It takes: ${Object.keys(properties).join(', ')}`)
  }
  const missing = required.filter((key) => args[key] == null)
  if (missing.length > 0) throw new Error(`${name} needs ${missing.join(', ')}`)

  const message: Message = { ...command }
  for (const [key, value] of given) {
    const choices = properties[key].enum as unknown[] | undefined
    if (choices && !choices.includes(value)) throw new Error(`${name}: ${key} must be one of ${choices.join(', ')}`)
    message[FIELDS[key] ?? key.replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`)] = value
  }
  if (name === 'manage_window') {
    message.type = `window_${message.action}`
    delete message.action
  }
  return message
}

/** `@eN` is all an agent needs: the app looks it up. The table behind it is for scripts, and grows with the page. */
export function dropRefTable(tool: string, result: unknown): void {
  if (tool === 'webview_find_element' || tool === 'get_cached_dom') delete (result as { refs?: unknown }).refs
}

type Image = { type: 'image'; data: string; mimeType: string }
type ImageHolder = { base64?: string; mimeType?: string }

/** Take the images out of a result, so they reach the model as images and not as base64 text. */
export function liftImages(result: unknown): Image[] {
  if (typeof result !== 'object' || result === null) return []
  const { screenshot, artifact } = result as { screenshot?: ImageHolder; artifact?: ImageHolder }
  const images: Image[] = []
  for (const holder of [result as ImageHolder, screenshot, artifact]) {
    if (typeof holder?.base64 !== 'string' || typeof holder.mimeType !== 'string') continue
    images.push({ type: 'image', data: holder.base64, mimeType: holder.mimeType })
    delete holder.base64
    delete holder.mimeType
  }
  return images
}
