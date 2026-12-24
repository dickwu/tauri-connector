#!/usr/bin/env bun
/** Take a screenshot. Optional args: [output_path] [max_width]
 *  Format is inferred from extension: .png (default), .jpg/.jpeg, .webp
 */
import { writeFileSync } from 'node:fs';
import { printWarnings, sendOrExit } from './connector.ts';

const outPath = process.argv[2] || '/tmp/screenshot.png';
const maxWidth = process.argv[3] ? parseInt(process.argv[3], 10) : 1280;

const ext = outPath.split('.').pop()?.toLowerCase() || 'png';
const format = ext === 'jpg' || ext === 'jpeg' ? 'jpeg' : ext === 'webp' ? 'webp' : 'png';

const result = await sendOrExit({
  type: 'screenshot',
  format,
  quality: 80,
  max_width: maxWidth,
  window_id: 'main',
}) as { base64?: string; width?: number; height?: number; method?: string } | null;
printWarnings(result);

if (result?.base64) {
  const buf = Buffer.from(result.base64, 'base64');
  writeFileSync(outPath, buf);
  const method = result.method || 'unknown';
  console.log(`Saved ${outPath} (${buf.length} bytes, ${result.width}x${result.height}, ${method})`);
} else {
  console.error('No screenshot data returned');
  process.exit(1);
}
