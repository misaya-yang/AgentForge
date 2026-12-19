import { test, expect } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";
import { consoleRouteInventory } from "../src/config/routeInventory";
import { installClientAuth, seedClientPrefs } from "./support/helpers";

// Run against the configured owned deployment/fixture server. No account,
// service, dataset or credential mutation is permitted by this read-only gate.
for (const [route, fixture] of consoleRouteInventory) {
  test(`WCAG 2.2 AA route ${route}`, async ({ page }) => {
    if (route === "/login") await page.route("**/api/auth/session", handler => handler.fulfill({ status: 401, contentType: "application/json", body: JSON.stringify({ detail: "anonymous_fixture" }) }));
    else await installClientAuth(page, { roles: ["admin"], permissions: ["admin:*"], effective_permissions: ["admin:*"] });
    await page.goto(fixture);
    if (route !== "/") await expect.poll(() => new URL(page.url()).pathname).toBe(fixture);
    await expect(page.locator("#root")).not.toBeEmpty();
    await expect(page.locator("h1, h2, [role=alert], main, form").first()).toBeVisible();
    await expect(page.locator("body")).not.toContainText("Something went wrong");
    await expect(page.locator("body")).not.toContainText("Loading...");
    if (route === "/login") await page.locator("details summary").first().click();
    const result = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21aa", "wcag22aa"]).analyze();
    // All AA violations fail, including moderate label/structure issues.
    expect(result.violations, JSON.stringify(result.violations)).toEqual([]);
  });
}

test("Assistant quick actions opens a named dialog from the keyboard and restores focus on Escape", async ({ page }) => {
  const name = "Add files, images, or sources";
  await seedClientPrefs(page, { locale: "en-US" });
  await installClientAuth(page);
  const modelId = "mock-quick-actions-model";
  const responses: Record<string, unknown> = {
    "/api/v1/setup/state": { configured: true, missing: [], mode: "environment" },
    "/api/v1/assistant/models": { models: [{ id: modelId, name: "Quick actions model", provider: "mock", context_window: 32768 }] },
    "/api/v1/assistant/config": { default_model_id: modelId, available_providers: ["mock"], kb_enabled: false, web_search_enabled: false },
    "/api/v1/assistant/datasets": { datasets: [] },
    "/api/v1/assistant/local-nodes": { devices: [] },
    "/api/v1/connectors/available": [],
    "/api/v1/sessions": [],
  };
  await page.route("**/api/v1/**", (route) => {
    const url = new URL(route.request().url());
    if (route.request().method() !== "GET" || !(url.pathname in responses)) return route.fallback();
    return route.fulfill({ status: 200, json: responses[url.pathname] });
  });

  await page.goto("/assistant");
  const trigger = page.getByRole("button", { name, exact: true });
  await expect(trigger).toBeEnabled();
  await expect(trigger).toHaveAttribute("aria-haspopup", "dialog");
  await expect(trigger).toHaveAttribute("aria-expanded", "false");
  for (const key of ["Enter", "Space"]) {
    await trigger.focus();
    await page.keyboard.press(key);
    const dialog = page.getByRole("dialog", { name, exact: true });
    await expect(dialog).toBeVisible();
    await expect(trigger).toHaveAttribute("aria-expanded", "true");
    await expect(dialog).not.toHaveAttribute("aria-modal", "true");
    const id = await dialog.getAttribute("id");
    expect(id).toBeTruthy();
    await expect(trigger).toHaveAttribute("aria-controls", id!);
    await expect(dialog.getByRole("button", { name: "Add photos and files" })).toBeFocused();

    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await expect(trigger).toHaveAttribute("aria-expanded", "false");
    await expect(trigger).toBeFocused();
  }
});
