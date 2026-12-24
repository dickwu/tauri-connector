import { Connection, ConnectorError, findEndpoint, unwrap, type Endpoint, type Message } from './connector.ts'

/** The connection to the app. When it has closed, the next call finds the app again. */
export class Session {
  private connection?: Connection
  private opening?: Promise<Connection>
  /** Set by `driver_session start` with a port; otherwise the app is discovered, on `host` if it named one. */
  private endpoint?: Endpoint
  private host?: string
  /** Counts the changes made by `driver_session`, so that a connect notices one that came meanwhile. */
  private changes = 0

  async call(msg: Message): Promise<unknown> {
    const connection = await this.connect()
    return unwrap(msg, await connection.request(msg))
  }

  /** The `driver_session` tool. */
  async control({ action, host, port, ...others }: { action?: unknown; host?: string; port?: number }): Promise<string> {
    const [unknown] = Object.keys(others)
    if (unknown) throw new ConnectorError('invalid_arguments', `driver_session has no argument ${unknown}. It takes: action, host, port`)
    if (action === 'start') {
      this.disconnect()
      this.host = host || undefined
      this.endpoint = port == null
        ? undefined
        : { host: host || process.env.TAURI_CONNECTOR_HOST || '127.0.0.1', port, source: 'driver_session' }
      return `Connected to ${(await this.connect()).url}`
    }
    if (action === 'stop') {
      this.disconnect()
      return 'Disconnected'
    }
    return this.connection?.isOpen ? `Connected to ${this.connection.url}` : 'Not connected'
  }

  private disconnect(): void {
    this.connection?.close()
    this.connection = undefined
    this.opening = undefined
    this.changes += 1
  }

  private async connect(): Promise<Connection> {
    if (this.connection?.isOpen) return this.connection
    this.opening ??= this.open()
    return this.opening
  }

  private async open(): Promise<Connection> {
    const { changes } = this
    try {
      const connection = await Connection.open(this.endpoint ?? await findEndpoint(this.host))
      if (changes === this.changes) return this.connection = connection
      connection.close()
      throw new ConnectorError('connection_failed', `driver_session gave up the connection to ${connection.url} before it was ready. Nothing was sent.`)
    } finally {
      if (changes === this.changes) this.opening = undefined
    }
  }
}
