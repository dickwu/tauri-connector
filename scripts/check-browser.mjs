// Usage: node scripts/check-browser.mjs chromium [webkit]
// Without its browser a suite fails far from the cause, or never ends. Starting it is the
// only check that also covers a stale install and missing system libraries.
const names = process.argv.slice(2);
for (const name of names) {
  try {
    const playwright = await import('playwright');
    await playwright[name].launch();
  } catch (error) {
    console.error(`${error.message}\n\nThe browser tests cannot start ${name}. Run: npm ci && npx playwright install ${names.join(' ')}`);
    process.exit(1);
  }
}
process.exit(0); // Playwright kills the browsers it started on exit.
