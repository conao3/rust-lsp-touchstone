// The web UI in a browser: the built binary serves the page, and the strict server is the language
// server it starts. The page must log nothing to the browser console.
const { test, expect } = require("@playwright/test");
const { spawn } = require("node:child_process");
const path = require("node:path");
const readline = require("node:readline");

const root = path.resolve(__dirname, "../..");
const bin = process.env.LSP_TOUCHSTONE_BIN ?? path.join(root, "target/debug/lsp-touchstone");

let ui;
let url;
let consoleMessages;

test.beforeEach(async ({ page }) => {
  ui = spawn(bin, ["client", "start-web-ui"], { cwd: root, stdio: ["ignore", "pipe", "inherit"] });
  const [line] = await new Promise((resolve, reject) => {
    ui.once("error", reject);
    readline.createInterface({ input: ui.stdout }).once("line", (text) => resolve([text]));
  });
  url = JSON.parse(line).Url;
  consoleMessages = [];
  page.on("console", (message) => consoleMessages.push(message.text()));
  page.on("pageerror", (error) => consoleMessages.push(String(error)));
});

test.afterEach(async () => {
  ui.kill();
});

const row = (page, text) => page.locator("#rows tr", { hasText: text });

async function send(page, method, params) {
  return page.evaluate(
    async ([name, text]) => {
      const kind = name === "initialized" ? "sendNotification" : "sendRequest";
      return gql(`mutation($m: String!, $p: String) { ${kind}(method: $m, params: $p) { seq } }`, { m: name, p: text });
    },
    [method, params && JSON.stringify(params)],
  );
}

test("a session is shown live, survives a reload and stops", async ({ page }) => {
  await page.goto(url);
  await expect(page.locator("#connection")).toHaveText("live");
  await page.locator("#command").fill(`'${bin}' server run-server`);
  await page.locator("#start").click();
  await expect(page.locator("#stop")).toBeEnabled();

  await send(page, "initialize", { processId: null, rootUri: null, capabilities: {} });
  await expect(row(page, "initialize")).toHaveCount(2);
  await send(page, "initialized", {});
  await page.evaluate(() => gql(`mutation { openFile(path: "Cargo.toml", languageId: "toml") { seq } }`));
  await expect(row(page, "textDocument/didOpen")).toHaveCount(1);

  await page.reload();
  await expect(page.locator("#connection")).toHaveText("live");
  await expect(row(page, "textDocument/didOpen")).toHaveCount(1);

  await page.locator("#stop").click();
  await expect(page.locator("#stop")).toBeDisabled();
  expect(consoleMessages).toEqual([]);
});

test("a page without the token is refused and says what to open", async ({ page }) => {
  await page.goto(new URL("/", url).href);
  await expect(page.locator("#connection")).toHaveText("refused");
  await expect(page.locator("#status")).toContainText("open the URL lsp-touchstone printed");
});
