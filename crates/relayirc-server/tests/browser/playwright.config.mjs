import { defineConfig, devices } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  timeout: 30_000,
  fullyParallel: true,
  forbidOnly: Boolean(process.env.CI),
  // Firefox on CI rarely ignores a press on Connect; see `record` in relay.mjs.
  // What passes only the second time is reported as flaky.
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? [['list'], ['github']] : 'list',
  use: { trace: 'retain-on-failure' },
  projects: [
    { name: 'chromium', use: devices['Desktop Chrome'] },
    { name: 'firefox', use: devices['Desktop Firefox'] },
    { name: 'webkit', use: devices['Desktop Safari'] },
    { name: 'phone', use: devices['Pixel 7'], testMatch: 'phone.spec.mjs' },
    { name: 'iphone', use: devices['iPhone 15'], testMatch: 'phone.spec.mjs' },
  ].map((project) => ({ testIgnore: project.testMatch ? [] : 'phone.spec.mjs', ...project })),
});
