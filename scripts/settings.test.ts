import { test, expect } from "bun:test";
import { readFile } from "node:fs/promises";

// What a click in the Settings window writes to settings.json, without a window or a core.
const source = await readFile(new URL("../defaults/frame/settings/main.js", import.meta.url), "utf8");
// settings.json as the mod sees it through readTextFile / writeTextFile.
const disk: {
  raw: string | null;
  writes: number;
  fail?: string;
  readFail?: string;
  race?: string;
  beforeWrite?: () => Promise<void>;
  toasts: any[];
} = { raw: null, writes: 0, toasts: [] };

function resetDisk(raw: string | null, { fail, readFail, race }: Pick<typeof disk, "fail" | "readFail" | "race"> = {}) {
  Object.assign(disk, { raw, writes: 0, fail, readFail, race, beforeWrite: undefined, toasts: [] });
  shown.name = "example";
}

function delayNextWrite() {
  let signalStarted!: () => void;
  let release!: () => void;
  const started = new Promise<void>((resolve) => { signalStarted = resolve; });
  const released = new Promise<void>((resolve) => { release = resolve; });
  disk.beforeWrite = () => {
    disk.beforeWrite = undefined;
    signalStarted();
    return released;
  };
  return { started, release };
}
const shown = {
  name: "example",
  options: {
    zebra: { kind: "switch", label: "Zebra", default: false },
    apple: { kind: "switch", label: "Apple", default: true },
    mode: { kind: "choice", label: "Sidebar button", default: "rail", choices: [
      { value: "rail", label: "Rail" }, { value: "hide", label: "Hide" },
    ] },
  },
};
const element: any = new Proxy({}, {
  get: () => () => element,
});
type Rendered = {
  items: (Rendered | string)[];
  id?: string;
  background?: string;
  click?: (event: unknown, cx: unknown) => void;
};

function recordElement() {
  const node: Rendered = { items: [] };
  const proxy: any = new Proxy(node, {
    get(target, method) {
      if (method in target || method === "id" || method === "click" || method === "background") {
        if (method === "id" && !target.id) return (id: string) => { target.id = id; return proxy; };
        return Reflect.get(target, method);
      }
      if (method === "child") return (item: Rendered | string, mode?: string) => {
        node.items.push(typeof item === "string" && mode !== "verbatim" ? translateText(item) : item);
        return proxy;
      };
      if (method === "children") return (items: Rendered[]) => { node.items.push(...items); return proxy; };
      if (method === "when") return (yes: boolean, build: (el: Rendered) => void) => { if (yes) build(proxy); return proxy; };
      if (method === "bg") return (color: string) => { node.background = color; return proxy; };
      if (method === "on_click") return (action: Rendered["click"]) => { node.click = action; return proxy; };
      return () => proxy;
    },
  });
  return proxy;
}

function* renderedItems(node: Rendered | string): Iterable<Rendered | string> {
  yield node;
  if (typeof node !== "string") for (const child of node.items) yield* renderedItems(child);
}

function control(tree: Rendered | string, id: string) {
  return Array.from(renderedItems(tree)).find((item): item is Rendered => typeof item !== "string" && item.id === id);
}

function activeLayout(tree: Rendered, name: string) {
  const tile = `st-l-${name}`;
  const section = tree.items.find((item) => control(item, tile));
  expect(section).toBeDefined();
  return section!;
}

let updateState: Record<string, unknown> = { core: { version: "0.1.22" } };
let record = false;
let translateText = (text: string) => text;
let platform = "linux";
let wslList: { code: number; stdout: string; stderr: string } | Error;
const commands: string[] = [];
let otherLayouts: Record<string, { title?: string }> = {};
let activeOptions: Record<string, boolean | string> = {};
let appliedScrollback = 10000;
let appliedLanguage: string | undefined;
const makeElement = () => record ? recordElement() : element;
let unavailable: Record<string, unknown> = {};
const values: Record<string, any> = {
  View: class {},
  div: makeElement,
  h_flex: makeElement,
  v_flex: makeElement,
  svg: makeElement,
  Popup: { new: makeElement },
  window: () => ({ platform }),
  updates: () => updateState,
  rebuildsOnLaunch: () => false,
  hc: async () => ({ code: 0, stdout: '{"machines":[]}', stderr: "" }),
  exec: async () => {
    if (wslList instanceof Error) throw wslList;
    return wslList;
  },
  layout: () => shown.name ? otherLayouts[shown.name] ?? shown : null,
  settings: () => ({ terminal_scrollback_lines: appliedScrollback, language: appliedLanguage }),
  themes: () => [],
  layouts: () => ["example", ...Object.keys(otherLayouts)],
  run: (cmd: string, args: { name: string }) => {
    commands.push(cmd);
    if (cmd === "layout.switch") shown.name = args.name;
  },
  layoutOptions: () => activeOptions,
  unavailableLayoutOptions: () => unavailable,
  shared: () => shown.name,
  appHome: () => "/home",
  notify: (n: any) => { disk.toasts.push(n); },
  readTextFile: async () => {
    if (disk.readFail) throw new Error(disk.readFail);
    return disk.raw;
  },
  writeTextFile: async (_path: string, text: string, expected: string | null) => {
    disk.writes++;
    if (disk.beforeWrite) await disk.beforeWrite();
    if (disk.fail) throw new Error(disk.fail);
    if (disk.race !== undefined) {
      disk.raw = disk.race;
      disk.race = undefined;
    }
    if (expected !== disk.raw) throw new Error("changed since read");
    disk.raw = text;
  },
};
const names = [...source.matchAll(/^import \{([^}]*)\}/gm)].flatMap(m => m[1].split(",").map(n => n.trim()));
const args = names.map(name => values[name] ?? (() => undefined));
const body = source.replace(/^import .*;\n/gm, "").replace("export default class Settings", "class Settings");
const { Settings, layoutScrollbackOverride } = new Function("herdr", ...names, `${body}\nreturn { Settings, layoutScrollbackOverride };`)(
  { translateText: (text: string) => translateText(text) }, ...args,
);

function settled(invoke: (cx: unknown) => void) {
  return new Promise<void>((done) => {
    invoke({ spawn: (task: (cx: unknown) => Promise<void>) => task({ notify: done }) });
  });
}

async function change(raw: string | null, edit: (q: Record<string, any>) => void, fail?: string, readFail?: string) {
  resetDisk(raw, { fail, readFail });
  const view = new Settings();
  await settled((cx) => view.change(edit, cx));
  return { view, toasts: disk.toasts };
}

test("unavailable positions keep their row, explain why, and cannot be clicked", () => {
  record = true;
  unavailable = {
    zebra: { blocked: { off: ["usage"] }, active: "on" },
    mode: { blocked: { hide: ["panel"] }, active: "rail" },
  };
  try {
    const view = new Settings();
    const tree = view.layoutOptionRows({});
    const strings = [...renderedItems(tree)].filter((item) => typeof item === "string");
    expect(strings).toContain("Zebra");
    expect(strings).toContain("Requires mod: usage.");
    expect(strings).toContain("Requires mod: panel.");
    expect(control(tree, "st-opt-zebra-0")).toBeDefined();
    expect(control(tree, "st-opt-zebra-0")?.click).toBeUndefined();
    expect(control(tree, "st-opt-zebra-1")?.click).toBeFunction();
    expect(control(tree, "st-opt-mode-0")?.click).toBeFunction();
    expect(control(tree, "st-opt-mode-1")?.click).toBeUndefined();
  } finally {
    record = false;
    unavailable = {};
  }
});

test("a change writes settings.json, keeping what else it holds", async () => {
  const { view, toasts } = await change('{"font_size": 15}', (q) => { q.wsl = "Ubuntu"; });
  expect(JSON.parse(disk.raw!)).toEqual({ font_size: 15, wsl: "Ubuntu" });
  expect(view.person).toEqual({ font_size: 15, wsl: "Ubuntu" });
  expect(toasts).toEqual([]);
});

test("the picker inherits Korean and keeps an explicit English choice after reload", async () => {
  record = true;
  appliedLanguage = "ko";
  try {
    resetDisk('{"zoom": 1.25}');
    const view = new Settings();
    await view.load();
    const picker = () => view.languagePicker({ raised: "selected" });
    const tree = picker();
    expect(control(tree, "st-lang-ko")?.background).toBe("selected");
    expect(control(tree, "st-lang-en")?.background).toBeUndefined();
    await settled((cx) => control(tree, "st-lang-en")!.click!({}, cx));
    expect(JSON.parse(disk.raw!)).toEqual({ zoom: 1.25, language: "en" });
    expect(control(picker(), "st-lang-en")?.background).toBe("selected");

    appliedLanguage = "en";
    await view.load();
    await settled((cx) => control(picker(), "st-lang-en")!.click!({}, cx));
    expect(JSON.parse(disk.raw!).language).toBe("en");
  } finally {
    appliedLanguage = undefined;
    record = false;
  }
});

test("English stays implicit when it is the inherited language or the host omits it", async () => {
  record = true;
  try {
    for (appliedLanguage of ["en", undefined]) {
      resetDisk("{}");
      const view = new Settings();
      await view.load();
      const tree = view.languagePicker({ raised: "selected" });
      expect(control(tree, "st-lang-en")?.background).toBe("selected");
      await settled((cx) => control(tree, "st-lang-en")!.click!({}, cx));
      expect(JSON.parse(disk.raw!)).toEqual({});
    }
  } finally {
    appliedLanguage = undefined;
    record = false;
  }
});

function scrollbackTest(name: string, fixture: {
  personal?: number;
  root?: number;
  options?: Record<string, unknown>;
  active?: typeof activeOptions;
  unavailable?: typeof unavailable;
  // The host's projected limit, before applying personal settings.
  override?: number;
}) {
  test(`scrollback ${name}`, async () => {
    const { personal, root, options, override } = fixture;
    record = true;
    try {
      // Node flattens Look into the layout root, before applying option sets.
      const layout = {
        id: "frame", title: "Custom", type: "row", children: [{ id: "panel", type: "row", children: [] }], options,
        ...(root === undefined ? {} : { terminal_scrollback_lines: root }),
      };
      otherLayouts = { custom: layout };
      activeOptions = fixture.active ?? {};
      unavailable = fixture.unavailable ?? {};
      const projected = layoutScrollbackOverride(layout, activeOptions, unavailable);
      expect(projected).toBe(override ?? null);
      const initial = personal ?? 10000;
      const hint = override === undefined
        ? "Lowering this limit can discard older lines."
        : `This layout uses ${override} lines. Your setting applies to layouts without a limit of their own.`;
      for (const [button, delta] of [["minus", -500], ["plus", 500]] as const) {
        resetDisk(personal === undefined ? null : JSON.stringify({ terminal_scrollback_lines: personal }));
        shown.name = "custom";
        const view = new Settings();
        view.previews = {};
        await view.load();
        const render = (expected: number) => {
          const saved = JSON.parse(disk.raw ?? "{}").terminal_scrollback_lines ?? 10000;
          appliedScrollback = projected ?? saved;
          expect(appliedScrollback).toBe(override ?? expected);
          const tree = view.look({}, { spawn() {} });
          const text = [...renderedItems(tree)].filter((item) => typeof item === "string");
          const start = text.indexOf("Terminal scrollback lines");
          expect(text.slice(start + 1, start + 5)).toEqual([hint, "−", String(expected), "+"]);
          return tree;
        };
        const action = control(render(initial), `st-terminal_scrollback_lines-${button}`)!.click!;
        await settled((cx) => action(null, cx));
        expect(disk.writes).toBe(1);
        expect(JSON.parse(disk.raw!)).toEqual({ terminal_scrollback_lines: initial + delta });
        render(initial + delta);
      }
    } finally {
      record = false;
      otherLayouts = {};
      shown.name = "example";
      activeOptions = {};
      unavailable = {};
      appliedScrollback = 10000;
    }
  });
}

for (const personal of [undefined, 10000, 23500]) {
  for (const root of [undefined, 500, 10000]) {
    scrollbackTest(`edits the personal limit (${personal ?? "unset"}) with layout limit ${root ?? "unset"}`, { personal, root, override: root });
  }
}

const fixed = { frame: { terminal_scrollback_lines: 10000 } };
const clear = { frame: { terminal_scrollback_lines: null } };
const zebra = { ...shown.options.zebra, set: { on: fixed, off: clear } };
const mode = { ...shown.options.mode, set: { rail: fixed, hide: clear } };

scrollbackTest("switch sets a limit equal to the personal default", {
  options: { zebra }, active: { zebra: true }, override: 10000,
});
scrollbackTest("switch clears the root limit and warns before and after edits", {
  root: 500, options: { zebra }, active: { zebra: false },
});
scrollbackTest("choice replaces the root limit", {
  root: 500, options: { mode }, active: { mode: "rail" }, override: 10000,
});
scrollbackTest("choice clears an absent limit", {
  options: { mode }, active: { mode: "hide" },
});
scrollbackTest("blocked switch uses the active off branch", {
  root: 500, options: { zebra }, active: { zebra: true },
  unavailable: { zebra: { blocked: { on: ["meter"] }, active: "off" } },
});
scrollbackTest("blocked switch uses the active on branch", {
  options: { zebra }, active: { zebra: false }, override: 10000,
  unavailable: { zebra: { blocked: { off: ["meter"] }, active: "on" } },
});
scrollbackTest("blocked choice uses the active rail branch", {
  options: { mode }, active: { mode: "hide" }, override: 10000,
  unavailable: { mode: { blocked: { hide: ["panel"] }, active: "rail" } },
});
scrollbackTest("fully blocked switch applies neither branch", {
  root: 500, options: { zebra }, active: { zebra: false }, override: 500,
  unavailable: { zebra: { blocked: { on: ["meter"], off: ["panel"] }, active: null } },
});
scrollbackTest("later choice clears the switch in declaration order", {
  root: 500, options: { zebra, mode }, active: { mode: "hide", zebra: true },
});
scrollbackTest("later switch overrides the choice in reverse declaration order", {
  options: { mode, zebra }, active: { zebra: true, mode: "hide" }, override: 10000,
});
scrollbackTest("a child limit and unrelated root fields leave the previous override intact", {
  options: { zebra, mode: { ...mode, set: { hide: { frame: { gap: 8 }, panel: { terminal_scrollback_lines: 500 } } } } },
  active: { zebra: true, mode: "hide" }, override: 10000,
});

test("scrollback falls back to the effective limit without a layout and edits the latest personal value", async () => {
  resetDisk(null);
  shown.name = "";
  record = true;
  try {
    const view = new Settings();
    view.previews = {};
    await view.load();
    expect([...renderedItems(view.look({}, { spawn() {} }))]).toContain("Lowering this limit can discard older lines.");
    appliedScrollback = 500;
    const tree = view.look({}, { spawn() {} });
    expect([...renderedItems(tree)]).toContain("This layout uses 500 lines. Your setting applies to layouts without a limit of their own.");
    disk.raw = '{"terminal_scrollback_lines":15500}';
    const plus = control(tree, "st-terminal_scrollback_lines-plus")!.click!;
    await settled((cx) => plus(null, cx));
    expect(JSON.parse(disk.raw!)).toEqual({ terminal_scrollback_lines: 16000 });
  } finally {
    record = false;
    shown.name = "example";
    appliedScrollback = 10000;
  }
});

type Choice = (value: string, cx: unknown) => void;

function captureChoice(view: InstanceType<typeof Settings>, render: () => void) {
  let choose!: Choice;
  view.layoutOptionPicker = (_t: unknown, _id: string, _options: unknown, _selected: unknown, action: Choice) => {
    choose = action;
    return element;
  };
  render();
  return (value: string) => settled((cx) => choose(value, cx));
}

async function clickFirstOption(raw: string, race?: string, clicks = 1) {
  resetDisk(raw, { race });
  const view = new Settings();
  const labels: string[] = [];
  const actions: ((event: unknown, cx: unknown) => void)[] = [];
  view.row = (_t: unknown, label: string) => { labels.push(label); return element; };
  view.toggle = (_t: unknown, _id: string, _on: boolean, action: (event: unknown, cx: unknown) => void) => {
    actions.push(action);
    return element;
  };
  captureChoice(view, () => view.layoutOptionRows({}));
  expect(labels).toEqual(["Zebra", "Apple", "Sidebar button"]);
  await Promise.all(Array.from({ length: clicks }, () => settled((cx) => actions[0](null, cx))));
}

function layoutChoice(view: InstanceType<typeof Settings>) {
  view.row = () => element;
  view.toggle = () => element;
  return captureChoice(view, () => view.layoutOptionRows({}));
}

test("the Layout card follows a pick and brings its options with it", () => {
  resetDisk(null);
  otherLayouts = Object.fromEntries(Array.from({ length: 11 }, (_, i) => [
    `other-${i}`, { title: `Other ${i}` },
  ]));
  record = true;
  try {
    const view = new Settings();
    view.previews = {};
    view.layoutTitles = Object.fromEntries(Object.entries(otherLayouts).map(([name, { title }]) => [name, title]));
    const cx = { spawn() {}, notify() {} };
    const first = view.layoutPicker({}, cx);
    const firstActive = activeLayout(first, "example");
    expect(Array.from(renderedItems(firstActive))).toContain("Zebra");
    expect(control(firstActive, "st-opt-zebra")).toBeDefined();
    expect(control(firstActive, "st-l-other-0")).toBeUndefined();
    expect(Array.from(renderedItems(first))).toContain("11");
    const next = control(first, "st-l-other-0");
    expect(next).toBeDefined();
    next!.click!(null, cx);

    const second = view.layoutPicker({}, cx);
    const active = activeLayout(second, "other-0");
    expect(Array.from(renderedItems(active))).toContain("Other 0");
    expect(Array.from(renderedItems(active))).toContain("This layout has no options.");
    expect(control(second, "st-opt-zebra")).toBeUndefined();
    expect(control(active, "st-l-example")).toBeUndefined();
    expect(Array.from(renderedItems(second))).toContain("11");

    otherLayouts = { "other-0": otherLayouts["other-0"], "other-1": otherLayouts["other-1"] };
    const third = Array.from(renderedItems(view.layoutPicker({}, cx)));
    expect(third).toContain("2");
  } finally {
    record = false;
    otherLayouts = {};
  }
});

test("an option click can save when settings.json is empty", async () => {
  resetDisk("");
  await layoutChoice(new Settings())("hide");
  expect(JSON.parse(disk.raw!)).toEqual({ layouts: { example: { mode: "hide" } } });
  expect(disk.toasts).toEqual([]);
});

test("overlapping clicks keep the layout each control was rendered for", async () => {
  resetDisk('{"layouts":{"example":{"mode":"rail"},"other":{"mode":"hide"}},"keep":1}');
  const view = new Settings();
  const example = layoutChoice(view);
  const write = delayNextWrite();
  const pending = example("hide");
  await write.started;
  shown.name = "other";
  const other = layoutChoice(view);
  const second = other("rail");
  write.release();
  await Promise.all([pending, second]);
  expect(JSON.parse(disk.raw!)).toEqual({ layouts: { example: { mode: "hide" }, other: { mode: "rail" } }, keep: 1 });
  expect(disk.toasts).toEqual([]);
});

test("an option click retries a conflict and preserves unrelated choices", async () => {
  const raw = '{"layouts":{"example":{"retired":"keep"},"other":{"mode":"full"}},"outside":1}';
  const raced = '{"layouts":{"example":{"retired":"keep"},"other":{"mode":"full"}},"outside":2}';
  await clickFirstOption(raw, raced);
  expect(disk.writes).toBe(2);
  expect(JSON.parse(disk.raw!)).toEqual({
    layouts: { example: { retired: "keep", zebra: true }, other: { mode: "full" } },
    outside: 2,
  });
  expect(disk.toasts).toEqual([]);
});

test("two switch clicks before reload flip the latest saved value twice", async () => {
  await clickFirstOption('{"layouts":{"example":{"zebra":"retired","keep":1}}}', undefined, 2);
  expect(JSON.parse(disk.raw!)).toEqual({ layouts: { example: { zebra: false, keep: 1 } } });
  expect(disk.writes).toBeGreaterThanOrEqual(2);
  expect(disk.toasts).toEqual([]);
});

test("an option click leaves malformed settings maps alone", async () => {
  for (const raw of ['{"layouts":[]}', '{"layouts":{"example":[]}}']) {
    await clickFirstOption(raw);
    expect(disk.raw).toBe(raw);
    expect(disk.writes).toBe(0);
    expect(disk.toasts[0].body).toContain("must be an object");
  }
});

test("a broken settings.json is never written over, and says so", async () => {
  for (const raw of ['{"font_size": 15, "theme": "x",}', "null", "[]", "42", "{broken"]) {
    const { toasts } = await change(raw, (q) => { q.wsl = "Ubuntu"; });
    expect(disk.writes).toBe(0);
    expect(toasts).toEqual([{ title: "settings.json has errors: fix it first", level: "error" }]);
  }
});

test("a write that keeps failing is reported, not dropped", async () => {
  const { view, toasts } = await change("{}", (q) => { q.wsl = "Ubuntu"; }, "disk full");
  expect(disk.writes).toBe(3);
  expect(toasts).toEqual([{ title: "Not saved to settings.json", body: "disk full", level: "error" }]);
  expect(view.person?.wsl).toBeUndefined();
});

test("a settings.json that can't be read, or an edit that throws, says why", async () => {
  const unread = await change("{}", (q) => { q.wsl = "Ubuntu"; }, undefined, "permission denied");
  expect(disk.writes).toBe(0);
  expect(unread.toasts).toEqual([{ title: "Cannot read settings.json", body: "permission denied", level: "error" }]);

  const thrown = await change("{}", () => { throw new Error("no such section"); });
  expect(disk.writes).toBe(0);
  expect(thrown.toasts).toEqual([{ title: "Cannot read settings.json", body: "no such section", level: "error" }]);
});

test("Settings surfaces distro list failures and recovers without losing the selected distro", async () => {
  const view = new Settings();
  view.person = { wsl: "Ubuntu" };
  view.wslDistros = [];
  platform = "windows";
  try {
    wslList = new Error("wsl.exe unavailable");
    await view.loadMachines();
    expect(view.wslListError).toContain("Couldn't list WSL distros: wsl.exe unavailable");
    expect(view.person.wsl).toBe("Ubuntu");
    wslList = { code: 1, stdout: "", stderr: "WSL is starting" };
    await view.loadMachines();
    expect(view.wslListError).toContain("WSL is starting");
    wslList = { code: 0, stdout: "Ubuntu\r\n日本語\r\nubuntu\r\ndocker-desktop\r\n", stderr: "" };
    await view.loadMachines();
    expect(view.wslListError).toBeNull();
    expect(view.wslDistros).toEqual(["Ubuntu", "日本語"]);
  } finally {
    platform = "linux";
  }
});

test("Settings WSL Restart runs app.restart without requesting an update", () => {
  const view = new Settings();
  view.person = { wsl: "Ubuntu" };
  view.wslDistros = ["Ubuntu"];
  view.machineList = [];
  commands.length = 0;
  record = true;
  platform = "windows";
  try {
    const restart = control(view.machines({}), "st-wsl-restart");
    expect(restart?.click).toBeFunction();
    restart!.click!(null, {});
    expect(commands).toEqual(["app.restart"]);
  } finally {
    record = false;
    platform = "linux";
  }
});

test("Settings localizes composed machine statuses and restart hints while preserving machine names", () => {
  const view = new Settings();
  view.person = { wsl: "Ubuntu" };
  view.wslDistros = ["Ubuntu"];
  view.machineList = [];
  view.machineBusy = {};
  view.machineResults = {};
  record = true;
  platform = "windows";
  const labels: Record<string, string> = {
    "Connected": "연결됨",
    "connected": "연결됨",
    "Restart to switch to Ubuntu": "다시 시작하면 Ubuntu로 전환됩니다",
  };
  translateText = (text) => labels[text] ?? text;
  try {
    const local = control(view.machines({}), "st-local-machine");
    expect([...renderedItems(local!)]).toContain("연결됨 · hc 0.1.22 · 다시 시작하면 Ubuntu로 전환됩니다");
    const remote = view.machineRow({}, { name: "Connected", state: "connected", target: "dev@host", version: "0.1.22" }, "0.1.22");
    const text = [...renderedItems(remote)];
    expect(text).toContain("Connected");
    expect(text).toContain("dev@host · 연결됨 · hc 0.1.22");
  } finally {
    record = false;
    platform = "linux";
    translateText = (text) => text;
  }
});

test("Settings saves the chosen distro at once and keeps what else settings.json holds", async () => {
  resetDisk('{"font":"Geist","core":"/home/Name With Space/hc"}');
  const view = new Settings();
  view.handle = { focus() {} };
  await view.load();
  await settled((cx) => view.selectWsl("Ubuntu", cx));
  const expected = { font: "Geist", core: "/home/Name With Space/hc", wsl: "Ubuntu" };
  expect(view.person).toEqual(expected);
  expect(JSON.parse(disk.raw!)).toEqual(expected);
});

test("Settings saves Windows as no distro", async () => {
  resetDisk('{"font":"Geist","wsl":"Ubuntu"}');
  const view = new Settings();
  view.handle = { focus() {} };
  await view.load();
  await settled((cx) => view.selectWsl(null, cx));
  expect(view.person).toEqual({ font: "Geist" });
  expect(JSON.parse(disk.raw!)).toEqual({ font: "Geist" });
});

test("Settings translates a new download and a staged restart separately", () => {
  const originalUpdates = updateState;
  record = true;
  try {
    updateState = { mode: "notify", app: { updates: true, available: "0.1.3", ready: "0.1.2" }, core: {} };
    const translations: Record<string, string> = {
      "0.1.3 is available.": "0.1.3 버전으로 업데이트할 수 있습니다.",
      "0.1.2 is ready. Restart to install it.": "0.1.2 버전이 준비되었습니다. 다시 시작하면 설치됩니다.",
    };
    translateText = (text) => translations[text] ?? text;
    const view = new Settings();
    const tree = view.updates({});
    expect([...renderedItems(tree)]).toContain("0.1.3 버전으로 업데이트할 수 있습니다. 0.1.2 버전이 준비되었습니다. 다시 시작하면 설치됩니다.");
    expect(control(tree, "st-app-download")).toBeDefined();
    expect(control(tree, "st-app-update")).toBeDefined();
  } finally {
    updateState = originalUpdates;
    translateText = (text) => text;
    record = false;
  }
});
