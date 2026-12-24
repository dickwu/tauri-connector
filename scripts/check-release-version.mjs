// Usage: node scripts/check-release-version.mjs v1.2.3
// The four crates share one version, and a release is found by its tag: the CLI's
// self-update compares its own version with it. Refuse a tag they do not all match.
import { readFileSync } from 'node:fs';

const manifests = ['plugin/Cargo.toml', 'crates/client/Cargo.toml', 'crates/cli/Cargo.toml', 'crates/mcp-server/Cargo.toml'];
const tag = process.argv[2] ?? '';
const mismatched = manifests
  .map(path => {
    const manifest = readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');
    return { path, version: /^\[package\][^[]*?^version\s*=\s*"([^"]+)"/mu.exec(manifest)?.[1] };
  })
  .filter(({ version }) => !version || tag !== `v${version}`);

if (mismatched.length) {
  for (const { path, version } of mismatched) console.error(`${path} has version ${version}, but the tag is ${tag || 'missing'}`);
  process.exit(1);
}
console.log(`${tag} matches all ${manifests.length} crates`);
