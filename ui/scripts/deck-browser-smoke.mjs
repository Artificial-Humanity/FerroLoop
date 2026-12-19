import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [base, ownerToken, dist, fixtureJson] = process.argv.slice(2);
const [hosted, external] = JSON.parse(fixtureJson);
const modulePath = process.env.PLAYWRIGHT_MODULE;
const { chromium } = await import(modulePath ? pathToFileURL(modulePath).href : "playwright");
const browser = await chromium.launch({ executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE });
try {
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  const pageErrors = [];
  const writes = [];
  page.on("pageerror", (error) => pageErrors.push(error));
  page.on("request", (request) => {
    if (request.method() !== "GET" && /\/(prompt|queue)(\/|$)/.test(new URL(request.url()).pathname)) {
      writes.push(request.url());
    }
  });
  await page.addInitScript((token) => {
    window.localStorage.setItem("fl_hub_session_token", token);
  }, ownerToken);

  const html = await readFile(join(dist, "index.html"), "utf8");
  const entry = html.match(/<script[^>]*type="module"[^>]*src="([^"]+)"/)?.[1];
  assert.ok(entry, "root Vite entry");
  const entryResponse = page.waitForResponse((response) => new URL(response.url()).pathname === entry);
  await page.goto(base);
  assert.deepEqual(await (await entryResponse).body(), await readFile(join(dist, entry)));

  for (const [persona, thread, reply] of [hosted, external, hosted]) {
    const hostedSelection = persona === hosted[0];
    const classification = hostedSelection
      ? '[data-active-hosted-node-id="smoke-node"]'
      : ':not([data-active-hosted-node-id])';
    const selection = page.locator(
      '[data-testid="cockpit-workspace"][data-active-session-id="' + thread + '"]' + classification,
    );
    const chat = selection.getByTestId("chat-pane");
    const selectedName = page.getByTestId("tier-agent-name");

    await page.getByTestId("agent-row-" + persona).click();
    await selection.waitFor();
    await chat.getByText(reply, { exact: true }).waitFor();
    assert.equal(await selectedName.textContent(), persona);

    // Arm the listener only once this exact session is active. Matching a new
    // request avoids picking up an earlier background transcript response.
    const native = page.waitForRequest((request) =>
      request.method() === "GET"
      && request.url() === new URL("/api/v1/sessions/" + thread + "/transcript", base).href);
    await chat.getByTestId("chat-refresh-btn").click();
    const response = await (await native).response();
    assert.ok(response?.ok());
    const payload = await response.json();
    assert.equal(payload.resolved_session_id, thread);
    assert.ok(payload.turns.some((turn) => turn.role === "assistant" && turn.content === reply));
    assert.equal(await selectedName.textContent(), persona);
    await chat.getByText(reply, { exact: true }).waitFor();
    const other = hostedSelection ? external[2] : hosted[2];
    assert.equal(await chat.getByText(other, { exact: true }).count(), 0);
  }

  const doctor = page.waitForResponse((response) =>
    new URL(response.url()).pathname === "/api/v1/doctor/prompt-queue" && response.ok());
  await page.getByTestId("left-panel-tab-watch").click();
  await page.getByRole("heading", { name: "Prompt Queue Observatory" }).waitFor();
  const snapshot = await (await doctor).json();
  assert.deepEqual(snapshot.queue, []);
  assert.equal(snapshot.refusal_history, "complete");
  await page.getByText("Route refusal history complete").waitFor();
  await page.getByText("0 recorded archive refusals").waitFor();
  await page.getByText(/0 waiting · 0 sending · 0 refused · 0 unconfirmed/).waitFor();
  assert.deepEqual(writes, []);
  assert.deepEqual(pageErrors, []);

  const phone = await browser.newPage({ viewport: { width: 390, height: 844 }, hasTouch: true });
  phone.on("pageerror", (error) => pageErrors.push(error));
  await phone.addInitScript((token) => {
    window.localStorage.setItem("fl_hub_session_token", token);
  }, ownerToken);
  await phone.clock.install();
  await phone.goto(base);
  await phone.getByTestId("phone-tab-watch").click();
  const observatory = phone.getByRole("region", { name: "Prompt Queue Observatory" });
  await observatory.getByText(/0 waiting · 0 sending · 0 refused · 0 unconfirmed/).waitFor();
  // Reuse the seat label with an earlier, pinned thread in the retained queue record.
  const earlier = "10000000-0000-4000-8000-000000000099";
  await phone.route("**/api/v1/doctor/prompt-queue", (route) => route.fulfill({ json: {
    ...snapshot,
    refusal_history: "partial",
    queue: [{ id: "archive", session_id: hosted[0], intended_codex_thread_id: earlier,
      state: "refused", codex_thread_unavailable: "archived", unconfirmed_age_ms: null }],
  } }));
  await phone.clock.fastForward(61_000);
  await observatory.getByText("1 recorded archive refusal").waitFor();
  await observatory.getByText("Route refusal history partial").waitFor();
  const alert = observatory.getByText("Queue archive refusal from earlier dispatch · Codex thread " + earlier);
  assert.equal(await alert.count(), 0);
  await phone.clock.fastForward(61_000);
  await alert.waitFor();
  assert.ok(await observatory.evaluate((el) => el.scrollWidth <= el.clientWidth));
  assert.deepEqual(pageErrors, []);
} finally {
  await browser.close();
}
