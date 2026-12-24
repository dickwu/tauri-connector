#!/usr/bin/env node

import { Server } from '@modelcontextprotocol/sdk/server/index.js'
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js'
import { CallToolRequestSchema, ListToolsRequestSchema } from '@modelcontextprotocol/sdk/types.js'
import { ConnectorError } from './connector.ts'
import { Session } from './session.ts'
import { dropRefTable, liftImages, toCommand, tools } from './tools.ts'

const driverSession = {
  name: 'driver_session',
  description: 'Start/stop connection to a running Tauri app. Other tools connect by themselves',
  inputSchema: {
    type: 'object' as const,
    properties: {
      action: { type: 'string', enum: ['start', 'stop', 'status'] },
      host: { type: 'string' },
      port: { type: 'number' },
    },
    required: ['action'],
    additionalProperties: false,
  },
}

const session = new Session()
const server = new Server({ name: 'tauri-connector', version: '0.1.0' }, { capabilities: { tools: {} } })

server.setRequestHandler(ListToolsRequestSchema, () => ({ tools: [driverSession, ...tools] }))

server.setRequestHandler(CallToolRequestSchema, async ({ params: { name, arguments: args = {} } }) => {
  try {
    const result = name === driverSession.name ? await session.control(args) : await session.call(toCommand(name, args))
    dropRefTable(name, result)
    const images = liftImages(result)
    const text = typeof result === 'string' ? result : JSON.stringify(result)
    return { content: [{ type: 'text' as const, text }, ...images] }
  } catch (error) {
    const { message } = error as Error
    const details = error instanceof ConnectorError ? { error: message, code: error.code, outcome: error.outcome } : { error: message }
    return { isError: true, content: [{ type: 'text' as const, text: JSON.stringify(details) }] }
  }
})

await server.connect(new StdioServerTransport())
console.error('[tauri-connector-mcp] Server started on stdio')
