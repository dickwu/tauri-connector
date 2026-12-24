import assert from 'node:assert/strict';
import { readFileSync, writeFileSync, existsSync } from 'node:fs';
import { basename, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const load = path => JSON.parse(readFileSync(resolve(root, path), 'utf8'));
const source = 'docs/upgrade-acceptance.json';
const data = load(source);
const acceptance = data.acceptanceFiles.flatMap(file => load(file).map(row => ({ file, ...row })));
const dimensions = ['implemented', 'unitVerified', 'integrationVerified', 'nativeVerified', 'ciVerified'];
const ids = [...Array.from({ length: 108 }, (_, i) => `UP-T${String(i + 1).padStart(3, '0')}`),
  ...Array.from({ length: 36 }, (_, i) => `UP-PK${String(i + 1).padStart(3, '0')}`)];
assert.deepEqual(acceptance.map(row => row.id), ids, 'Every acceptance ID must occur exactly once and in spec order');
const missing = new Map();
const checkEvidence = (file, id, paths) => {
  for (const path of paths) {
    if (existsSync(resolve(root, path.split('#')[0]))) continue;
    const where = `${path} in ${file}`;
    missing.set(where, (missing.get(where) ?? new Set()).add(id));
  }
};
for (const row of data.requirements) checkEvidence(source, row.id, row.evidence);
for (const row of acceptance) {
  for (const field of dimensions) {
    assert.ok(['pending', 'partial', 'complete', 'passed', 'failed', 'blocked', 'not_applicable'].includes(row[field]?.status), `${row.id}.${field} needs an explicit state`);
    assert.ok(Array.isArray(row[field].evidence), `${row.id}.${field} needs evidence links`);
    if (['complete', 'passed'].includes(row[field].status)) assert.ok(row[field].evidence.length, `${row.id}.${field} cannot pass without evidence`);
    checkEvidence(row.file, row.id, row[field].evidence);
  }
  for (const platform of ['macos', 'windows', 'linux']) assert.ok(row.nativePlatforms[platform], `${row.id} needs ${platform} native state`);
}
if (missing.size) {
  console.error('Evidence that no longer exists; name its new path:');
  for (const [where, rows] of missing) console.error(`  ${where} (${[...rows].join(', ')})`);
  process.exit(1);
}

const escape = value => String(value).replaceAll('|', '\\|').replaceAll('\n', ' ');
const cell = state => escape(state.status);
const links = paths => [...new Set(paths)].map(path => `[${basename(path)}](../${path})`).join(', ');
let report = `# Upgrade v1.1 implementation and verification status\n\n`;
report += `Current delivery state: **${data.overallStatus}**. The 144 requirements below are tracked individually; pending requirements remain in scope.\n\n`;
report += `Baseline HEAD: \`${data.baseline.head}\`; initial worktree: ${data.baseline.worktree}. `;
report += `Fresh tool versions, commands, test names and log hashes: [baseline evidence](upgrade-evidence/baseline.json). `;
report += `The machine-readable sources are [upgrade-acceptance.json](upgrade-acceptance.json) and the rows in [acceptance](acceptance); regenerate this page with \`npm run acceptance:render\`.\n\n${data.statusPolicy}\n\n`;
report += `## Baseline audit\n\n| ID | State | Observed baseline |\n| --- | --- | --- |\n`;
for (const row of data.baselineFindings) report += `| ${row.id} | ${row.status} | ${escape(row.note)} |\n`;
report += `\n## Implementation requirements\n\n| Requirement | State | Evidence |\n| --- | --- | --- |\n`;
for (const row of data.requirements) report += `| ${row.id} ${escape(row.title)} | ${row.status} | ${links(row.evidence)} |\n`;
report += `\n## Platform capability and evidence\n\n| Platform | Code | Build | Native | CI | Boundary |\n| --- | --- | --- | --- | --- | --- |\n`;
for (const [name, row] of Object.entries(data.platforms)) report += `| ${name} | ${row.code} | ${row.build} | ${row.native} | ${row.ci} | ${escape(row.note)} |\n`;
report += `\n## Acceptance matrix\n\nEach row retains its required assertion, notes, commands and platform results in the JSON. Evidence may support several requirements, but each state is independently assigned. \`nativeVerified\` never follows from a service mock or Chromium result.\n\n`;
report += `| ID / scenario | implemented | unitVerified | integrationVerified | nativeVerified | ciVerified | Evidence | Not verified |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n`;
for (const row of acceptance) {
  const evidence = links(dimensions.flatMap(field => row[field].evidence));
  report += `| ${row.id} ${escape(row.scenario)} | ${dimensions.map(field => cell(row[field])).join(' | ')} | ${evidence} | ${escape(row.unverifiedAssertions.join(' '))} |\n`;
}
report += `\n## Known limits and remaining verification\n\n${data.knownLimits.map(note => `- ${note}`).join('\n')}\n\n## Reproduction commands\n\nRun from the repository root with the checked-in lockfiles. Native smoke requires the isolated fixture and a desktop session (Linux CI uses Xvfb/WebKitGTK).\n\n\`\`\`sh\n${data.reproduction.join('\n')}\n\`\`\`\n`;
const target = resolve(root, 'docs/upgrade-implementation-status.md');
if (process.argv.includes('--check')) {
  assert.equal(readFileSync(target, 'utf8'), report, 'Acceptance Markdown is stale; run npm run acceptance:render');
  console.log('PASS: 144 distinct IDs, independent evidence states, existing evidence links, synchronized report');
} else {
  writeFileSync(target, report);
  console.log('Rendered 144 acceptance rows and implementation/platform status');
}
