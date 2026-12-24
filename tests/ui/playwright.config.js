const { defineConfig } = require("@playwright/test");

module.exports = defineConfig({
  testDir: __dirname,
  outputDir: "../../test-out/ui",
  timeout: 30_000,
  reporter: "list",
  use: { browserName: "chromium" },
});
