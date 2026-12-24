#!/usr/bin/env bun
/** DOM snapshot. Args: [mode] [selector] [--max-tokens N] [--no-split] [--no-react] [--no-portals]
 *  mode: ai (default) | accessibility | structure
 */
import { sendAndPrint } from './connector.ts';

const args = process.argv.slice(2);
const noReact = args.includes('--no-react');
const noPortals = args.includes('--no-portals');
const maxTokensIdx = args.indexOf('--max-tokens');
const maxTokens = maxTokensIdx !== -1 ? parseInt(args[maxTokensIdx + 1], 10) : undefined;
const noSplit = args.includes('--no-split');
const [mode = 'ai', selector] = args.filter((arg, i) => !arg.startsWith('--') && args[i - 1] !== '--max-tokens');

await sendAndPrint({
  type: 'dom_snapshot',
  mode,
  ...(selector ? { selector } : {}),
  ...(maxTokens !== undefined ? { max_tokens: maxTokens } : {}),
  ...(noSplit ? { no_split: true } : {}),
  react_enrich: !noReact,
  follow_portals: !noPortals,
  window_id: 'main',
});
