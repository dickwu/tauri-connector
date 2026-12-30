import assert from 'node:assert/strict';
import { cpSync, readdirSync, readFileSync, writeFileSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { assertRequiredJobs } from './ci-aggregate.mjs';

const root = new URL('../', import.meta.url);
const read = path => readFileSync(new URL(path, root), 'utf8');

test('UP-T002 a behavioral mutation of the shipped input helper fails real regression assertions', () => {
  const directory = mkdtempSync(join(tmpdir(), 'connector-helper-mutation-'));
  try {
    mkdirSync(join(directory, 'tests'));
    mkdirSync(join(directory, 'js'));
    writeFileSync(join(directory, 'tests/input.test.cjs'), read('plugin/tests/input.test.cjs'));
    const helper = read('plugin/js/input.js');
    writeFileSync(join(directory, 'js/input.js'), helper);
    const env = { ...process.env };
    delete env.NODE_TEST_CONTEXT;
    const execute = () => spawnSync(process.execPath, ['--test', join(directory, 'tests/input.test.cjs')], { encoding: 'utf8', env });
    assert.equal(execute().status, 0, 'The unmodified shipped helper must pass the copied original test');
    const mutant = helper.replace('expected = text;', 'expected = String(el.value) + text;');
    assert.notEqual(mutant, helper, 'Mutation must match a real production behavior');
    writeFileSync(join(directory, 'js/input.js'), mutant);
    const failed = execute();
    assert.equal(failed.status, 1, 'Appending instead of filling must fail the unchanged tests');
    assert.match(failed.stdout + failed.stderr, /fill replaces rather than appends/u);
    assert.doesNotMatch(failed.stdout + failed.stderr, /SyntaxError/u);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('UP-T003 test dependencies are exact, locked and developer-path independent', () => {
  const pkg = JSON.parse(read('package.json'));
  const lock = JSON.parse(read('package-lock.json'));
  for (const [name, version] of Object.entries(pkg.devDependencies)) {
    assert.match(version, /^\d+\.\d+\.\d+$/u);
    assert.equal(lock.packages[`node_modules/${name}`].version, version);
    assert.ok(lock.packages[`node_modules/${name}`].integrity);
  }
  for (const path of ['plugin/tests/workflow/page.test.cjs', 'examples/workflow-fixture/scripts/prepare.mjs']) {
    assert.doesNotMatch(read(path), /(?:\/Users\/|\/Volumes\/|\/home\/[^/]+\/)/u);
  }
  assert.doesNotMatch(read('plugin/tests/workflow/page.test.cjs'), /exec(?:File)?\('agent-browser'/u);
});

test('UP-T004 UP-T055 plugin checks declare all desktop platforms and feature combinations', () => {
  const ci = read('.github/workflows/ci.yml');
  for (const os of ['ubuntu-latest', 'macos-latest', 'windows-latest']) assert.ok(ci.includes(os));
  for (const job of ['plugin-check:', 'fixture-build:', 'native-smoke:', 'page-runtime:', 'docs-and-skills:']) assert.ok(ci.includes(job));
  for (const features of ['xcap', 'native-screenshot', 'xcap,native-screenshot']) assert.ok(ci.includes(features));
  assert.ok(ci.includes('--no-default-features'));
  assert.doesNotMatch(ci, /continue-on-error:\s*true/u);
});

test('UP-T008 aggregate rejects failed, skipped, cancelled and absent required jobs', () => {
  const jobs = Object.fromEntries(['core-contracts', 'plugin-check', 'plugin-intel-macos', 'page-runtime', 'fixture-build', 'native-smoke', 'docs-and-skills', 'build'].map(name => [name, { result: 'success' }]));
  assert.doesNotThrow(() => assertRequiredJobs(jobs));
  for (const result of ['failure', 'skipped', 'cancelled', undefined]) {
    assert.throws(() => assertRequiredJobs({ ...jobs, 'plugin-check': { result } }), /plugin-check/u);
  }
  const { build, ...missing } = jobs;
  assert.throws(() => assertRequiredJobs(missing), /build/u);
});

test('UP-T081 native capture declares only its bounded diagnostic and ingress permissions', () => {
  const build = read('plugin/build.rs');
  const permission = read('plugin/permissions/default.toml');
  assert.match(build, /"capture_self_test"/);
  assert.match(build, /"push_capture_events"/);
  assert.match(permission, /"allow-capture-self-test"/);
  assert.match(permission, /"allow-push-capture-events"/);
  assert.doesNotMatch(permission, /allow-all|\*/);
});

const jobsOf = workflow => new Map(read(`.github/workflows/${workflow}`).split('\njobs:\n')[1]
  .split(/\n(?=  [a-z][a-z-]*:\n)/u).map(job => [job.match(/^\s*([a-z-]+):/u)[1], job]));

const featureSets = (text, list) => text.match(list)[1].match(/'[^']*'|[^\s,]+/gu).map(name => name.replaceAll("'", ''));
const pluginFeatures = () => featureSets(jobsOf('ci.yml').get('plugin-check'), /features: \[(.*)\]/u);

test('every CI and release job has its own time limit', () => {
  for (const workflow of ['ci.yml', 'release.yml']) {
    const jobs = jobsOf(workflow);
    assert.ok(jobs.size >= 4, workflow);
    // GitHub's default lets a hanging job hold a runner for six hours.
    for (const [name, job] of jobs) assert.match(job, /^    timeout-minutes: \d+$/mu, `${workflow} ${name}`);
  }
});

test('the core crates are tested once on every desktop system', () => {
  const jobs = jobsOf('ci.yml');
  assert.match(jobs.get('core-contracts'), /os: \[ubuntu-latest, macos-latest, windows-latest\]/u);
  const testing = [...jobs].filter(([, job]) => /cargo test .*-p connector-/u.test(job)).map(([name]) => name);
  assert.deepEqual(testing, ['core-contracts']);
});

test('jobs that build different features do not share a dependency cache', () => {
  const jobs = jobsOf('ci.yml');
  const key = name => jobs.get(name).match(/rust-cache@\S+\n\s+with:\n(?:\s+(?:#|workspaces:).*\n)*\s+key: (.*)/u)?.[1] ?? '';
  assert.match(key('fixture-build'), /matrix\.connector/u);
  const plugin = key('plugin-check');
  assert.match(plugin, /matrix\.features/u);
  const keys = pluginFeatures().map(name => new Function('matrix', `return ${plugin.replace(/^\$\{\{|\}\}$/gu, '')}`)({ features: name }));
  assert.equal(new Set(keys).size, 4, keys.join(' '));
  // The cache service refuses a key with a comma, and the cache is then never saved.
  for (const value of keys) assert.match(value, /^[a-z-]+$/u);
});

test('the Linux check for a Mac covers the feature sets of CI', () => {
  assert.deepEqual(featureSets(read('scripts/check-linux-sysroot.sh'), /task_features in (.*); do/u), pluginFeatures());
});

test('a release finds the dependency caches of the CI build', () => {
  // Their names contain the job, its key and every CARGO_* variable.
  const named = workflow => [
    jobsOf(workflow).get('build').match(/rust-cache@.*(?:\n +with:\n +key: .*)?/u)[0],
    ...read(`.github/workflows/${workflow}`).match(/^ {2}CARGO_\w+: .*$/gmu),
  ];
  assert.deepEqual(named('release.yml'), named('ci.yml'));
});

test('the fixture app is built with the default features of the plugin', () => {
  const listed = (path, name) => JSON.parse(read(path).match(new RegExp(`^${name} = (\\[.*\\])$`, 'mu'))[1]);
  const features = listed('plugin/Cargo.toml', 'default').map(name => `tauri-plugin-connector/${name}`);
  assert.ok(features.length > 1);
  const enabled = listed('examples/workflow-fixture/Cargo.toml', 'dev-connector');
  for (const feature of features) assert.ok(enabled.includes(feature), `the fixture is built without ${feature}`);
  assert.deepEqual(listed('examples/workflow-fixture/Cargo.toml', 'default'), ['dev-connector']);
  assert.match(jobsOf('ci.yml').get('fixture-build'), /if: matrix\.connector == 'on'\n\s+run: cargo build --locked --manifest-path \S+ --target-dir target\n/u);
});

test('npm test and CI run every test file, and the page suites also in WebKit', () => {
  const { scripts } = JSON.parse(read('package.json'));
  const suites = ['test:helpers', 'test:browser', 'test:webkit', 'test:contracts'];
  assert.equal(scripts.test, suites.map(name => `npm run ${name}`).join(' && '));
  const inCi = [...suites, 'check:typescript'];
  for (const name of inCi) assert.ok(read('.github/workflows/ci.yml').includes(`      - run: npm run ${name}\n`), `CI does not run ${name}`);

  const commands = inCi.filter(name => name !== 'test:webkit').flatMap(name => scripts[name].split(' '));
  const runs = path => commands.some(word => new RegExp(`^${word.replaceAll('.', '\\.').replaceAll('*', '[^/]*')}$`, 'u').test(path));
  for (const directory of ['plugin/tests', 'plugin/src', 'scripts', 'examples/workflow-fixture/scripts']) {
    const files = readdirSync(new URL(directory, root), { recursive: true }).map(name => `${directory}/${name.replaceAll('\\', '/')}`);
    for (const path of files.filter(name => /\.test\.[cm]?js$/u.test(name))) assert.ok(runs(path), `nothing runs ${path}`);
  }

  for (const command of scripts['test:webkit'].split(' && ')) assert.match(command, /^node --env-file=scripts\/webkit\.env /u);
  assert.match(read('scripts/webkit.env'), /^CONNECTOR_TEST_BROWSER=webkit$/mu);
});

test('a release is built only from a tag that matches every crate', () => {
  const jobs = jobsOf('release.yml');
  assert.match(jobs.get('verify-ci'), /check-release-version\.mjs "\$TAG_NAME"/u);
  assert.match(jobs.get('build'), /needs: verify-ci/u);
  const check = tag => spawnSync(process.execPath, ['scripts/check-release-version.mjs', ...tag], { cwd: root, encoding: 'utf8' });
  const version = read('crates/cli/Cargo.toml').match(/^version = "(.*)"$/mu)[1];
  assert.equal(check([`v${version}`]).status, 0);
  for (const tag of [['v0.0.1'], [version], []]) {
    const refused = check(tag);
    assert.equal(refused.status, 1, tag.join(''));
    for (const crate of ['plugin', 'crates/client', 'crates/cli', 'crates/mcp-server']) assert.ok(refused.stderr.includes(`${crate}/Cargo.toml has version ${version}`));
  }
});

test('the acceptance check names every evidence path that no longer exists', () => {
  const directory = mkdtempSync(join(tmpdir(), 'connector-acceptance-'));
  try {
    for (const path of ['scripts/upgrade-acceptance.mjs', 'docs/upgrade-acceptance.json', 'docs/acceptance']) {
      cpSync(new URL(path, root), join(directory, path), { recursive: true });
    }
    const result = spawnSync(process.execPath, [join(directory, 'scripts/upgrade-acceptance.mjs'), '--check'], { encoding: 'utf8' });
    assert.equal(result.status, 1, result.stdout);
    assert.match(result.stderr, /^  plugin\/src\/semantic\/core\.js in docs\/acceptance\/U3\.json \(UP-T037, /mu);
    assert.match(result.stderr, /^  plugin\/src\/runtime\/manager\.rs in docs\/upgrade-acceptance\.json \(U1\.1, /mu);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('npm test stops at once when a browser is missing', () => {
  const { scripts } = JSON.parse(read('package.json'));
  assert.equal(scripts.pretest, 'node scripts/check-browser.mjs chromium webkit');
  for (const suite of ['helpers', 'browser', 'webkit']) assert.match(scripts[`pretest:${suite}`], /^node scripts\/check-browser\.mjs /u);
  const env = { ...process.env, PLAYWRIGHT_BROWSERS_PATH: join(tmpdir(), 'connector-no-browsers') };
  const missing = spawnSync(process.execPath, ['scripts/check-browser.mjs', 'chromium', 'webkit'], { cwd: root, env, encoding: 'utf8', timeout: 30_000 });
  assert.equal(missing.status, 1, missing.stderr);
  assert.match(missing.stderr, /npx playwright install chromium webkit/u);
});

test('every job that builds or runs the connector on Linux installs the same libraries', () => {
  const jobs = jobsOf('ci.yml');
  for (const [name, job] of jobs) {
    // A job pinned to the macOS runner never installs Linux packages.
    const uses = /tauri-plugin-connector|workflow-fixture/u.test(job) && !/^    runs-on: macos-latest$/mu.test(job);
    assert.equal(/apt-get install -y \$LINUX_LIBRARIES(?: xvfb dbus-x11 xdotool)?\n/u.test(job), uses, name);
  }
  assert.equal(read('.github/workflows/ci.yml').match(/apt-get install/gu).length, 3);
});

test('the tools are tried in a native window on every desktop system', () => {
  const native = jobsOf('ci.yml').get('native-smoke');
  assert.match(native, /os: \[ubuntu-latest, macos-latest, windows-latest\]/u);
  assert.match(native, /if: runner\.os != 'Linux'\n\s+run: node \S+\/tools-native-smoke\.mjs\n/u);
  assert.match(native, /if: runner\.os == 'Linux'\n\s+run: dbus-run-session -- xvfb-run -a node \S+\/tools-native-smoke\.mjs\n/u);
});

// runner-images#14823: slow Azure downloads never trigger apt's inactivity timeout.
for (const job of ['plugin-check', 'page-runtime', 'fixture-build', 'native-smoke']) test(`${job} CI skips the degraded Azure mirror but preserves Ubuntu fallbacks`, () => {
  const plugin = read('.github/workflows/ci.yml').split(`  ${job}:`)[1].split(/\n  [a-z][a-z-]*:/u)[0];
  const mirrorEdit = plugin.match(/sed -i '([^']+)' \/etc\/apt\/apt-mirrors\.txt/u);
  assert.ok(mirrorEdit, 'Remove the slow Azure mirror before installing desktop libraries');
  const download = plugin.indexOf(job === 'page-runtime' ? 'npx playwright install' : 'sudo apt-get update');
  assert.ok(plugin.indexOf(mirrorEdit[0]) < download);
  assert.match(plugin, /timeout-minutes:\s*8/u);
  const azure = 'http://azure.archive.ubuntu.com/ubuntu/\tpriority:1\n';
  const fallbacks = 'https://archive.ubuntu.com/ubuntu/\tpriority:2\nhttps://security.ubuntu.com/ubuntu/\tpriority:3\n';
  const result = spawnSync('sed', [mirrorEdit[1]], { input: azure + fallbacks, encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, fallbacks);
});
