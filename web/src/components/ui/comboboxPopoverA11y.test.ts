import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import vm from "node:vm";
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import ts from "typescript";

const require = createRequire(import.meta.url);
type Props = Record<string, unknown>;
type Component = React.ComponentType<Props>;

function loadPrimitive(name: "combobox" | "popover") {
  const exports: Record<string, Component> = {};
  const code = ts.transpileModule(
    readFileSync(new URL(`./${name}.tsx`, import.meta.url), "utf8"),
    {
      compilerOptions: {
        module: ts.ModuleKind.CommonJS,
        jsx: ts.JsxEmit.ReactJSX,
        target: ts.ScriptTarget.ES2022,
      },
    }
  ).outputText;

  const iconStub = () => React.createElement("svg", { "aria-hidden": "true" });
  const lucideProxy = new Proxy(
    {},
    {
      get: () => iconStub,
    }
  );

  vm.runInNewContext(code, {
    exports,
    document: { body: {} },
    require: (id: string) => {
      if (id === "@/lib/utils") {
        return { cn: (...items: unknown[]) => items.filter(Boolean).join(" ") };
      }
      if (id === "lucide-react") {
        return lucideProxy;
      }
      if (id === "react-dom") {
        return {
          createPortal: (node: React.ReactNode) => node,
        };
      }
      return require(id);
    },
  });

  return exports;
}

const el = React.createElement;

test("Combobox renders semantic combobox trigger and sibling clear button without nested interactive controls", () => {
  const { Combobox } = loadPrimitive("combobox");
  const html = renderToStaticMarkup(
    el(Combobox, {
      options: [
        { value: "alpha", label: "Alpha" },
        { value: "beta", label: "Beta" },
      ],
      value: "alpha",
      placeholder: "Choose option",
      searchPlaceholder: "Search options...",
    })
  );

  assert.match(
    html,
    /<button[^>]*type="button"[^>]*role="combobox"[^>]*aria-expanded="false"[^>]*aria-haspopup="listbox"/
  );
  assert.match(
    html,
    /<button[^>]*type="button"[^>]*aria-label="Clear selection"/
  );
  // Ensure clear button is a sibling after </button>, never nested inside the combobox trigger button
  const triggerCloseIdx = html.indexOf("</button>");
  const clearBtnIdx = html.indexOf('aria-label="Clear selection"');
  assert.ok(triggerCloseIdx > 0 && clearBtnIdx > triggerCloseIdx, "Clear button must be a sibling outside trigger button");
});

test("Popover renders type=button on fallback trigger, wires ARIA state/controls via useId, and portals content with matching id", () => {
  const { Popover, PopoverTrigger, PopoverContent } = loadPrimitive("popover");

  const closedHtml = renderToStaticMarkup(
    el(
      Popover,
      { open: false },
      el(PopoverTrigger, null, el("span", null, "Open")),
      el(PopoverContent, null, el("button", { type: "button" }, "Action"))
    )
  );
  assert.match(
    closedHtml,
    /<button[^>]*type="button"[^>]*aria-expanded="false"[^>]*aria-haspopup="dialog"/
  );
  assert.doesNotMatch(closedHtml, /aria-controls=/);

  const openHtml = renderToStaticMarkup(
    el(
      Popover,
      { open: true },
      el(PopoverTrigger, { asChild: true }, el("button", { type: "button" }, "Open")),
      el(PopoverContent, null, el("button", { type: "button" }, "Action"))
    )
  );
  const controlsMatch = openHtml.match(/aria-controls="([^"]+)"/);
  assert.ok(controlsMatch, "Open PopoverTrigger must expose aria-controls");
  const contentId = controlsMatch[1];
  assert.match(openHtml, /aria-expanded="true"/);
  assert.match(openHtml, /aria-haspopup="dialog"/);
  assert.ok(
    openHtml.includes(`id="${contentId}"`),
    `PopoverContent must render matching id="${contentId}"`
  );
});
