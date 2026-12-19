import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import React from "react";
import ts from "typescript";
import { needsGfmPlugin } from "./gfmDetection.ts";
import { splitStreamingMarkdownBlocks } from "./streamingMarkdown.ts";

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- JSX element inspection boundary for controlled component tests.
type ElementNode = { type: unknown; props: Record<string, any>; key: unknown };

function transpileAndLoad(
  relativePath: string,
  deps: Record<string, unknown>,
  globals: Record<string, unknown> = {},
  appended = "",
) {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- Transpiled CommonJS module exports.
  const exports: Record<string, any> = {};
  const source =
    readFileSync(new URL(relativePath, import.meta.url), "utf8").replace(
      "import.meta.env.VITE_ASSISTANT_UI_V2",
      '"true"',
    ) + appended;
  const transpiled = ts.transpileModule(source, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      jsx: ts.JsxEmit.ReactJSX,
      esModuleInterop: true,
      target: ts.ScriptTarget.ES2022,
    },
  }).outputText;
  vm.runInNewContext(transpiled, {
    exports,
    require: (name: string) => {
      assert.ok(name in deps, `Unexpected import ${name} in ${relativePath}`);
      return deps[name];
    },
    ...globals,
  });
  return exports;
}

function createStreamOutputHost() {
  const latexCopyCalls: boolean[] = [];
  const memos: Array<{ dependencies: unknown[]; value: unknown }> = [];
  const refs: Array<{ current: unknown }> = [];
  let memoCursor = 0;
  let refCursor = 0;

  const jsx = (type: unknown, props: Record<string, unknown>, key?: unknown): ElementNode => ({
    type,
    props,
    key,
  });

  const stableT = (key: string) => key;
  const react = {
    memo: (fn: unknown) => fn,
    lazy: (loader: () => Promise<{ default: unknown }>) => {
      const source = loader.toString();
      if (source.includes("./MathMarkdownBlock")) return "MathMarkdownBlock";
      if (source.includes("./GfmMarkdownBlock")) return "GfmMarkdownBlock";
      return "lazy";
    },
    useMemo: (fn: () => unknown, dependencies: unknown[]) => {
      const index = memoCursor++;
      const previous = memos[index];
      if (
        !previous ||
        dependencies.length !== previous.dependencies.length ||
        dependencies.some((value, i) => value !== previous.dependencies[i])
      ) {
        memos[index] = { dependencies, value: fn() };
      }
      return memos[index].value;
    },
    useRef: (initial: unknown) => refs[refCursor++] ?? (refs[refCursor - 1] = { current: initial }),
    useEffect: () => {},
    useState: (initial: unknown) => [typeof initial === "function" ? (initial as () => unknown)() : initial, () => {}],
    Suspense: "Suspense",
  };

  const mod = transpileAndLoad(
    "./StreamOutput.tsx",
    {
      react,
      "react/jsx-runtime": { jsx, jsxs: jsx },
      "react-markdown": { __esModule: true, default: "ReactMarkdown", defaultUrlTransform: (v: string) => v },
      "lucide-react": { ImageIcon: "img", Download: "dl", ExternalLink: "ext", FileDown: "fd" },
      "@/hooks/useLatexCopy": { useLatexCopy: (enabled: boolean) => latexCopyCalls.push(enabled) },
      "react-i18next": { useTranslation: () => ({ t: stableT }) },
      "@/lib/api": { api: { get: async () => ({ data: null }) } },
      "@/api/generatedTransport": { readApiBlob: async () => new Blob() },
      "@/api/assistant": { getArtifactDownloadUrl: (id: string) => `/api/v1/assistant/artifacts/${id}/download` },
      "@/lib/authenticatedDownload": { artifactAccessErrorKey: () => "", downloadAssistantArtifact: async () => {} },
      "@/hooks/use-toast": { toast: { error() {} } },
      "./gfmDetection": { needsGfmPlugin },
      "./streamingMarkdown": { splitStreamingMarkdownBlocks },
    },
    { Blob, URL, window: { open: () => null }, document: { createElement: () => ({}), body: { appendChild() {} } } },
    "\nexport { isRtlText as isRtlTextFixture, hasMathSyntax as hasMathSyntaxFixture };",
  );

  function render(text: string, isStreaming = true): ElementNode[] {
    memoCursor = 0;
    refCursor = 0;
    const tree = mod.StreamOutput({ text, isStreaming }) as ElementNode | null;
    if (!tree) return [];
    return tree.props.children[0] as ElementNode[];
  }

  return {
    render,
    latexCopyCalls,
    isRtlText: mod.isRtlTextFixture as (text: string) => boolean,
    hasMathSyntax: mod.hasMathSyntaxFixture as (text: string) => boolean,
  };
}

test("StreamOutput uses stable index keys across streaming token updates", () => {
  const h = createStreamOutputHost();
  const frame1 = h.render("First paragraph", true);
  const frame2 = h.render("First paragraph with more tokens", true);
  const frame3 = h.render("First paragraph with more tokens\n\nSecond paragraph", true);
  const frame4 = h.render("First paragraph with more tokens\n\nSecond paragraph growing", true);

  assert.equal(frame1.length, 1);
  assert.equal(frame1[0].key, 0);
  assert.equal(frame2[0].key, 0);

  assert.equal(frame3.length, 2);
  assert.deepEqual(
    frame3.map((el) => el.key),
    [0, 1],
  );
  assert.equal(frame4.length, 2);
  assert.deepEqual(
    frame4.map((el) => el.key),
    [0, 1],
  );
  // Completed block 0 keeps identical text and components references across frames.
  assert.equal(frame3[0].props.text, frame4[0].props.text);
  assert.equal(frame3[0].props.components, frame4[0].props.components);
});

test("StreamOutput routes math per block while enabling useLatexCopy when any block has math", () => {
  const h = createStreamOutputHost();
  const message = [
    "Plain prose paragraph without formulas.",
    "| Col A | Col B |\n| --- | --- |\n| 1 | 2 |",
    "Inline math $E = mc^2$ in block two.",
    "Another plain paragraph after math.",
  ].join("\n\n");

  const blocks = h.render(message, true);
  assert.equal(blocks.length, 4);
  assert.deepEqual(
    blocks.map((el) => el.key),
    [0, 1, 2, 3],
  );

  // Block 0: plain MarkdownBlock (not wrapped in Suspense)
  assert.notEqual(blocks[0].type, "Suspense");
  // Block 1: GfmMarkdownBlock inside Suspense
  assert.equal(blocks[1].type, "Suspense");
  assert.equal(blocks[1].props.children.type, "GfmMarkdownBlock");
  // Block 2: MathMarkdownBlock inside Suspense
  assert.equal(blocks[2].type, "Suspense");
  assert.equal(blocks[2].props.children.type, "MathMarkdownBlock");
  // Block 3: plain MarkdownBlock (does NOT get forced into MathMarkdownBlock)
  assert.notEqual(blocks[3].type, "Suspense");

  assert.equal(h.latexCopyCalls.at(-1), true);

  // Non-math message disables useLatexCopy (including escaped dollar signs)
  h.render("Price is \\$100 and no formula here.", true);
  assert.equal(h.latexCopyCalls.at(-1), false);
});

test("GfmMarkdownBlock and MathMarkdownBlock are wrapped in React.memo", () => {
  const REACT_MEMO_TYPE = Symbol.for("react.memo");
  const jsx = (type: unknown, props: Record<string, unknown>, key?: unknown) => ({ type, props, key });

  const gfmMod = transpileAndLoad("./GfmMarkdownBlock.tsx", {
    react: React,
    "react/jsx-runtime": { jsx, jsxs: jsx },
    "react-markdown": { __esModule: true, default: "ReactMarkdown", defaultUrlTransform: (v: string) => v },
    "remark-gfm": { __esModule: true, default: () => {} },
  });
  assert.equal(gfmMod.GfmMarkdownBlock.$$typeof, REACT_MEMO_TYPE);

  const mathMod = transpileAndLoad("./MathMarkdownBlock.tsx", {
    react: React,
    "react/jsx-runtime": { jsx, jsxs: jsx },
    "react-markdown": { __esModule: true, default: "ReactMarkdown", defaultUrlTransform: (v: string) => v },
    "remark-gfm": { __esModule: true, default: () => {} },
    "remark-math": { __esModule: true, default: () => {} },
    "rehype-katex": { __esModule: true, default: () => {} },
    "katex/dist/katex.min.css": {},
  });
  assert.equal(mathMod.MathMarkdownBlock.$$typeof, REACT_MEMO_TYPE);
});

test("isRtlText fast path matches full dominance calculation for LTR, RTL, and mixed inputs", () => {
  const h = createStreamOutputHost();

  function referenceIsRtlText(text: string): boolean {
    const plain = text
      .replace(/```[\s\S]*?```/g, "")
      .replace(/`[^`]*`/g, "")
      .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
      .replace(/[#*_~>\-|]/g, "");
    const rtlChars = (plain.match(/[\u0600-\u06FF\u0750-\u077F\u08A0-\u08FF\uFB50-\uFDFF\uFE70-\uFEFF\u0590-\u05FF]/g) || []).length;
    const ltrChars = (plain.match(/[a-zA-Z\u4E00-\u9FFF\u3400-\u4DBF\u3000-\u303F\u3040-\u309F\u30A0-\u30FF\uAC00-\uD7AF\u0400-\u04FF]/g) || []).length;
    const total = rtlChars + ltrChars;
    return total > 0 && rtlChars / total > 0.6;
  }

  const samples = [
    "",
    "Hello world! This is an English markdown response with `code` and [link](https://example.com).",
    "中文内容测试，包含标点和 English 单词。",
    "Привет мир, это тест на кириллице.",
    "مرحبا بالعالم هذا نص عربي كامل للاختبار",
    "שלום עולם זה טקסט בעברית לבדיקה",
    "سلام دنیا این یک متن فارسی است",
    "English text with a tiny Arabic word مرحبا inside",
    "مرحبا بالعالم with few words",
    "```ts\nconst arabic = 'مرحبا بالعالم هذا نص عربي';\n```\nMostly English explanation.",
    "[مرحبا بالعالم](https://example.com/very/long/english/url/path/that/should/be/stripped)",
    "12345 !@#$% ---",
  ];

  for (const sample of samples) {
    assert.equal(
      h.isRtlText(sample),
      referenceIsRtlText(sample),
      `Mismatch for sample: ${JSON.stringify(sample)}`,
    );
  }
});

test("ChatMessage isolates 500ms interval timer into memoized LiveActivityPill", () => {
  const REACT_MEMO_TYPE = Symbol.for("react.memo");
  const intervals: Array<{ fn: () => void; ms: number; cleared: boolean }> = [];
  const effects: Array<() => void | (() => void)> = [];
  const jsx = (type: unknown, props: Record<string, unknown>, key?: unknown): ElementNode => ({
    type,
    props,
    key,
  });

  const mockReact = {
    memo: React.memo,
    lazy: () => "lazy-component",
    Suspense: "Suspense",
    useState: (initial: unknown) => [typeof initial === "function" ? (initial as () => unknown)() : initial, () => {}],
    useEffect: (effect: () => void | (() => void)) => {
      effects.push(effect);
    },
  };

  const mockWindow = {
    setInterval: (fn: () => void, ms: number) => {
      const entry = { fn, ms, cleared: false };
      intervals.push(entry);
      return intervals.length;
    },
    clearInterval: (id: number) => {
      if (intervals[id - 1]) intervals[id - 1].cleared = true;
    },
  };

  const chatMod = transpileAndLoad(
    "../pages/assistant/components/ChatMessage.tsx",
    {
      react: mockReact,
      "react/jsx-runtime": { jsx, jsxs: jsx },
      "react-i18next": { useTranslation: () => ({ t: (k: string, opts?: { defaultValue?: string }) => opts?.defaultValue ?? k }) },
      "motion/react": { motion: { div: "motion-div", span: "motion-span" } },
      "lucide-react": {},
      "../thinkingPreview": { liveThinkingLabel: (_c: unknown, fallback: string) => fallback },
      "@/lib/utils": { cn: () => "" },
      "./ContextDisplay": { ContextDisplay: "ContextDisplay" },
      "./CitationDisplay": { CitationDisplay: "CitationDisplay" },
      "./Quiz": { QuizCard: "QuizCard" },
      "./ActivityPill": { ActivityPill: "ActivityPill" },
      "./rightPanelContext": { useRightPanel: () => ({ openActivity: () => {}, openSubagents: () => {} }) },
      "@/features/chat/messageRenderPerformance": { messageContainmentStyle: () => undefined },
      "../assistantOutcome": { assistantOutcome: () => undefined },
      "./activityTerminalState": { hasTerminalActivity: () => false },
      "@/lib/authenticatedDownload": {
        artifactAccessErrorKey: () => "",
        downloadAssistantArtifact: async () => {},
        openAssistantArtifact: async () => {},
      },
      "@/hooks/use-toast": { toast: { error() {} } },
    },
    { window: mockWindow },
  );

  // Render ChatMessage while streaming — ChatMessage itself must NOT schedule any interval.
  const chatFn = chatMod.ChatMessage.type;
  const tree = chatFn({
    message: {
      id: "msg-1",
      role: "assistant",
      content: "Streaming response",
      isStreaming: true,
      createdAt: new Date(Date.now() - 2500).toISOString(),
    },
  }) as ElementNode;

  assert.equal(effects.length, 0, "ChatMessage should not register a timer useEffect");
  assert.equal(intervals.length, 0, "ChatMessage should not call setInterval directly");

  // Locate the memoized LiveActivityPill element in ChatMessage's rendered tree.
  function findMemoPill(node: unknown): ElementNode | undefined {
    if (Array.isArray(node)) {
      for (const child of node) {
        const found = findMemoPill(child);
        if (found) return found;
      }
      return undefined;
    }
    if (node && typeof node === "object" && "type" in node && "props" in node) {
      const el = node as ElementNode;
      if (
        typeof el.type === "object" &&
        el.type !== null &&
        (el.type as { $$typeof?: symbol }).$$typeof === REACT_MEMO_TYPE &&
        "runActive" in el.props &&
        "onOpenActivity" in el.props
      ) {
        return el;
      }
      return findMemoPill(el.props.children);
    }
    return undefined;
  }

  const pillNode = findMemoPill(tree);
  assert.ok(pillNode, "ChatMessage should render a memoized LiveActivityPill");

  const pillFn = (pillNode.type as { type: (props: Record<string, unknown>) => ElementNode }).type;
  const activityEl = pillFn(pillNode.props);
  assert.equal(activityEl.type, "ActivityPill");
  assert.equal(activityEl.props.running, true);
  assert.equal(effects.length, 1, "LiveActivityPill should own the timer useEffect");

  const cleanup = effects[0]();
  assert.equal(intervals.length, 1);
  assert.equal(intervals[0].ms, 500);
  assert.equal(typeof cleanup, "function");
  (cleanup as () => void)();
  assert.equal(intervals[0].cleared, true);

  // When runActive is false, LiveActivityPill should not schedule an interval.
  effects.length = 0;
  intervals.length = 0;
  pillFn({ ...pillNode.props, runActive: false });
  assert.equal(effects.length, 1);
  effects[0]();
  assert.equal(intervals.length, 0);
});
