/// The Delete scenario sheet on a compact screen at an accessibility text size
/// (personal-cfo-i93n3.25). jsdom lays nothing out, so a fake layout stands in for it: a line holds
/// `charsPerLine` characters and is 20px tall.
import { act, fireEvent, screen, within } from "@testing-library/react";

import type { ScenarioDto } from "@/bindings";
import { COMPACT_QUERY } from "@/lib/compact";
import { renderWithClient } from "@/test/renderWithClient";

import { ScenariosView } from "./ScenariosView";

const mocks = vi.hoisted(() => ({
  scenarioList: vi.fn(),
  deleteScenario: vi.fn(),
  scenarioDeletedAppliedList: vi.fn(),
  recurringBillList: vi.fn(),
  incomeSourceList: vi.fn(),
  categoryList: vi.fn(),
  baseCurrency: vi.fn(),
  householdTimezone: vi.fn(),
}));
vi.mock("@/bindings", () => ({ commands: mocks }));

const ok = <T,>(data: T) => ({ status: "ok", data }) as const;

const LONG = "Retirement planning with a smaller monthly contribution — Conservative";
const SHORT = "Retirement planning";
const SPLIT_NAME = `Delete scenario? ${LONG}`;
const TODAY_NAME = `Delete “${LONG}”?`;

function scenario(name: string): ScenarioDto {
  return {
    id: "sce-1",
    name,
    description: null,
    applied_at: null,
    status: "draft",
    created_at: "2026-07-01T00:00:00Z",
    updated_at: "2026-07-01T00:00:00Z",
    expires_on: null,
    event_count: 3,
  };
}

let charsPerLine = 14;

function setUp({ compact = true, rootPx = 28 } = {}) {
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: compact && query === COMPACT_QUERY,
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
  }));
  document.documentElement.style.fontSize = `${rootPx}px`;
}

beforeEach(() => {
  charsPerLine = 14;
  for (const fn of Object.values(mocks)) fn.mockReset();
  mocks.scenarioList.mockResolvedValue(ok([scenario(LONG)]));
  mocks.deleteScenario.mockResolvedValue(ok(null));
  mocks.scenarioDeletedAppliedList.mockResolvedValue(ok([]));
  mocks.recurringBillList.mockResolvedValue(ok([]));
  mocks.incomeSourceList.mockResolvedValue(ok([]));
  mocks.categoryList.mockResolvedValue(ok([]));
  mocks.baseCurrency.mockResolvedValue(ok("USD"));
  mocks.householdTimezone.mockResolvedValue(ok("UTC"));
  vi.spyOn(Element.prototype, "clientWidth", "get").mockReturnValue(300);
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (
    this: HTMLElement,
  ) {
    return Math.ceil((this.textContent ?? "").length / charsPerLine) * 20;
  });
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  Reflect.deleteProperty(document, "fonts");
  document.documentElement.style.fontSize = "";
});

/// Open the sheet the way a tap does in WebKit: the button is clicked and never takes focus.
async function open(name = LONG) {
  mocks.scenarioList.mockResolvedValue(ok([scenario(name)]));
  const view = renderWithClient(<ScenariosView onOpenInCashFlow={vi.fn()} />);
  const opener = await screen.findByRole("button", { name: `Delete ${name}` });
  fireEvent.click(opener);
  const dialog = await screen.findByRole("dialog");
  return { opener, dialog, ...view };
}

const disclosure = (dialog: HTMLElement) => dialog.querySelector<HTMLButtonElement>("[aria-expanded]");
const shownLines = (dialog: HTMLElement) =>
  Array.from(disclosure(dialog)!.querySelectorAll("[data-name-line]"), (node) => node.textContent);
const heading = () => screen.getByText("Scenarios", { selector: "[tabindex='-1']" });
const resize = () =>
  act(() => {
    window.dispatchEvent(new Event("resize"));
  });

describe("Delete scenario sheet: when the name is collapsed", () => {
  it.each([
    { why: "compact, 27px, fits", compact: true, rootPx: 27, name: SHORT },
    { why: "compact, 27px, overflows", compact: true, rootPx: 27, name: LONG },
    { why: "compact, 28px, fits", compact: true, rootPx: 28, name: SHORT },
    { why: "not compact, 27px, fits", compact: false, rootPx: 27, name: SHORT },
    { why: "not compact, 27px, overflows", compact: false, rootPx: 27, name: LONG },
    { why: "not compact, 28px, fits", compact: false, rootPx: 28, name: SHORT },
    { why: "not compact, 28px, overflows", compact: false, rootPx: 28, name: LONG },
    { why: "compact, 28px, exactly two lines", compact: true, rootPx: 28, name: "a".repeat(28) },
  ])("keeps today's header: $why", async ({ compact, rootPx, name }) => {
    setUp({ compact, rootPx });
    const { dialog } = await open(name);
    expect(dialog).toHaveAccessibleName(`Delete “${name}”?`);
    const title = within(dialog).getByRole("heading");
    expect(title.textContent).toBe(`Delete “${name}”?`);
    expect(title.parentElement!.children).toHaveLength(1);
    expect(disclosure(dialog)).toBeNull();
  });

  it("collapses a name over two lines to its beginning and ending under a shorter title", async () => {
    setUp();
    const { dialog } = await open();
    expect(dialog).toHaveAccessibleName(SPLIT_NAME);
    const button = disclosure(dialog)!;
    expect(button).toHaveAttribute("type", "button");
    expect(button).toHaveAttribute("aria-expanded", "false");
    expect(button).toHaveAccessibleName(`${LONG}, Full name`);
    expect(shownLines(dialog)).toEqual(["Retirement…", "Conservative"]);
    for (const node of button.querySelectorAll("[data-name-line]")) {
      expect(node.closest("[aria-hidden='true']")).not.toBeNull();
    }
    expect(button.parentElement).toBe(within(dialog).getByRole("heading").parentElement);
    expect(document.getElementById(button.getAttribute("aria-controls")!)).not.toBeNull();
    // The measuring element does not stay behind.
    expect(button.parentElement!.children).toHaveLength(2);
    expect(within(dialog).getByRole("button", { name: "Cancel" })).toHaveFocus();
  });

  // jsdom does not turn a key into a click, so the click a browser sends after Enter or Space
  // (`detail: 0`) is fired here, once the key itself is seen to be left alone.
  const keyboard = (key: string) => (button: HTMLElement) => {
    expect(fireEvent.keyDown(button, { key })).toBe(true);
    expect(fireEvent.keyUp(button, { key })).toBe(true);
    fireEvent.click(button, { detail: 0 });
  };
  // A tap in WebKit: pointer and mouse events and a click, and the button never takes focus.
  const pointer = (button: HTMLElement) => {
    fireEvent.pointerDown(button);
    fireEvent.mouseDown(button);
    fireEvent.pointerUp(button);
    fireEvent.mouseUp(button);
    fireEvent.click(button, { detail: 1 });
  };

  it.each([
    { how: "Enter", activate: keyboard("Enter"), from: "disclosure" },
    { how: "Space", activate: keyboard(" "), from: "disclosure" },
    { how: "a pointer", activate: pointer, from: "Cancel" },
  ])(
    "toggles in place with $how without committing or moving focus",
    async ({ activate, from }) => {
      setUp();
      const { dialog } = await open();
      const button = disclosure(dialog)!;
      const focused =
        from === "Cancel" ? within(dialog).getByRole("button", { name: "Cancel" }) : button;
      focused.focus();

      activate(button);
      expect(disclosure(dialog)).toBe(button);
      expect(button).toHaveAttribute("aria-expanded", "true");
      expect(button).toHaveAccessibleName(`${LONG}, Show less`);
      expect(shownLines(dialog)).toEqual([LONG]);
      expect(dialog).toHaveAccessibleName(SPLIT_NAME);
      expect(focused).toHaveFocus();

      activate(button);
      expect(button).toHaveAttribute("aria-expanded", "false");
      expect(shownLines(dialog)).toEqual(["Retirement…", "Conservative"]);
      expect(focused).toHaveFocus();
      expect(screen.getByRole("dialog")).toBe(dialog);
      expect(mocks.deleteScenario).not.toHaveBeenCalled();
    },
  );

  // WebKit's default for a mousedown on a button moves focus to the dialog. jsdom has no such
  // default, so this checks that it is prevented.
  it("prevents the mousedown default, so a tap leaves focus where it was", async () => {
    setUp();
    const { dialog } = await open();
    expect(fireEvent.mouseDown(disclosure(dialog)!)).toBe(false);
  });

  it("is collapsed again on every open", async () => {
    setUp();
    const { opener, dialog } = await open();
    fireEvent.click(disclosure(dialog)!);
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    fireEvent.click(opener);
    expect(disclosure(await screen.findByRole("dialog"))).toHaveAttribute("aria-expanded", "false");
  });

  it("measures again when the width or the text size changes under an open sheet", async () => {
    setUp();
    const { dialog } = await open();
    charsPerLine = 27;
    resize();
    expect(shownLines(dialog)).toEqual([
      "Retirement planning with a…",
      "contribution — Conservative",
    ]);
    document.documentElement.style.fontSize = "16px";
    resize();
    expect(disclosure(dialog)).toBeNull();
    expect(dialog).toHaveAccessibleName(TODAY_NAME);
  });

  it("shows the whole name until the fonts are ready", async () => {
    setUp();
    const fonts = Object.assign(new EventTarget(), { status: "loading" });
    Object.defineProperty(document, "fonts", { configurable: true, value: fonts });
    const { dialog } = await open();
    expect(disclosure(dialog)).toBeNull();
    act(() => {
      fonts.status = "loaded";
      fonts.dispatchEvent(new Event("loadingdone"));
    });
    expect(shownLines(dialog)).toEqual(["Retirement…", "Conservative"]);
  });
});

describe("Delete scenario sheet: focus on a compact screen", () => {
  it.each(["Cancel", "Escape"])("%s returns to the row's Delete button", async (how) => {
    setUp();
    const { opener, dialog } = await open();
    if (how === "Cancel") fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    else fireEvent.keyDown(dialog, { key: "Escape" });
    await vi.waitFor(() => expect(opener).toHaveFocus());
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("a tap outside returns to the row's Delete button", async () => {
    setUp();
    const { opener, dialog } = await open();
    // The outside-pointer listener is attached on the next task.
    await act(() => new Promise((resolve) => setTimeout(resolve)));
    const overlay = dialog.previousElementSibling!;
    fireEvent.pointerDown(overlay);
    fireEvent.click(overlay);
    await vi.waitFor(() => expect(opener).toHaveFocus());
  });

  it("goes to the heading after a confirmed delete", async () => {
    setUp();
    const { dialog } = await open();
    mocks.scenarioList.mockResolvedValue(ok([]));
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete scenario" }));
    await vi.waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    await vi.waitFor(() => expect(heading()).toHaveFocus());
  });

  it("goes to the heading after a confirmed delete whose list read then fails", async () => {
    setUp();
    const { opener, dialog } = await open();
    mocks.scenarioList.mockRejectedValue(new Error("read failed"));
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete scenario" }));
    await vi.waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    await screen.findByText(/Couldn.t load your scenarios/);
    // The row is the one last read, so its button is still on the page.
    expect(opener).toBeInTheDocument();
    await vi.waitFor(() => expect(heading()).toHaveFocus());
  });

  it("returns to the row's Delete button on Cancel after an unknown outcome that kept it", async () => {
    setUp();
    const { opener, dialog } = await open();
    mocks.deleteScenario.mockRejectedValue(new Error("boom"));
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete scenario" }));
    const cancel = within(dialog).getByRole("button", { name: "Cancel" });
    await vi.waitFor(() => expect(within(dialog).getByRole("alert")).not.toBeEmptyDOMElement());
    await vi.waitFor(() => expect(cancel).toBeEnabled());
    fireEvent.click(cancel);
    await vi.waitFor(() => expect(opener).toHaveFocus());
  });

  it("goes to the heading on Cancel when the opener has gone, and keeps the name meanwhile", async () => {
    setUp();
    const { dialog } = await open();
    mocks.deleteScenario.mockRejectedValue(new Error("boom"));
    mocks.scenarioList.mockResolvedValue(ok([]));
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete scenario" }));
    const cancel = within(dialog).getByRole("button", { name: "Cancel" });
    await vi.waitFor(() => expect(within(dialog).getByRole("alert")).not.toBeEmptyDOMElement());
    await vi.waitFor(() => expect(cancel).toBeEnabled());
    expect(dialog).toHaveAccessibleName(SPLIT_NAME);
    expect(within(dialog).getByRole("button", { name: "Delete scenario" })).toBeDisabled();
    expect(disclosure(dialog)).toBeEnabled();
    fireEvent.click(cancel);
    await vi.waitFor(() => expect(heading()).toHaveFocus());
  });

  it("keeps the disclosure usable while the delete is running", async () => {
    setUp();
    const { dialog } = await open();
    mocks.deleteScenario.mockReturnValue(new Promise(() => {}));
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete scenario" }));
    const button = disclosure(dialog)!;
    expect(button).toBeEnabled();
    fireEvent.click(button);
    expect(button).toHaveAttribute("aria-expanded", "true");
  });

  it("leaves the desktop's focus behavior alone", async () => {
    setUp({ compact: false });
    const { opener, dialog } = await open();
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await vi.waitFor(() => expect(heading()).toHaveFocus());
    expect(opener).not.toHaveFocus();
  });
});
