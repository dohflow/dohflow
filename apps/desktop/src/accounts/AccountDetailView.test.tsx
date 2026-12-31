import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";

import { renderWithClient } from "@/test/renderWithClient";

import type {
  AccountViewDto,
  CardStatementForecastDto,
  CashFlowHistoryDto,
  MultiSeriesForecastDto,
} from "@/bindings";
import { COMPACT_QUERY } from "@/lib/compact";
import { AccountDetailView } from "./AccountDetailView";

const mocks = vi.hoisted(() => ({
  accountList: vi.fn(),
  cashFlowHistory: vi.fn(),
  futureCashByAccount: vi.fn(),
  cardStatementForecast: vi.fn(),
  transactionPage: vi.fn(),
  assertBalance: vi.fn(),
  accountUnexplained: vi.fn(),
  recordTransaction: vi.fn(),
}));

vi.mock("@/bindings", () => ({
  commands: {
    accountList: mocks.accountList,
    cashFlowHistory: mocks.cashFlowHistory,
    futureCashByAccount: mocks.futureCashByAccount,
    cardStatementForecast: mocks.cardStatementForecast,
    transactionPage: mocks.transactionPage,
    assertBalance: mocks.assertBalance,
    accountUnexplained: mocks.accountUnexplained,
    recordTransaction: mocks.recordTransaction,
  },
}));

const ok = <T,>(data: T) => ({ status: "ok", data }) as const;
const usd = (m: number) => ({ minor_units: m, currency: "USD" });
const band = (p10: number, p50: number, p90: number) => ({
  p10: usd(p10),
  p50: usd(p50),
  p90: usd(p90),
});

const CHECKING: AccountViewDto = {
  id: "acct-checking",
  name: "Everyday Checking",
  cashflow_role: "liquid_cash",
  subtype: "checking",
  active: true,
  balance: usd(841_255),
  notes: null,
  linked_account_id: null,
  linked_account_name: null,
};
const CARD: AccountViewDto = {
  id: "acct-card",
  name: "Venture X",
  cashflow_role: "credit_facility",
  subtype: "credit_card",
  active: true,
  balance: usd(-324_872),
  notes: null,
  linked_account_id: null,
  linked_account_name: null,
};

const HISTORY: CashFlowHistoryDto = {
  currency: "USD",
  start_date: "2026-07-10",
  end_date: "2026-07-14",
  accounts: [
    {
      account_id: CHECKING.id,
      name: CHECKING.name,
      subtype: "checking",
      tier: "spendable",
      days: [
        { date: "2026-07-10", closing: usd(900_000) },
        { date: "2026-07-14", closing: usd(841_255) },
      ],
    },
    {
      account_id: CARD.id,
      name: CARD.name,
      subtype: "credit_card",
      tier: "card",
      days: [
        { date: "2026-07-10", closing: usd(-300_000) },
        { date: "2026-07-14", closing: usd(-324_872) },
      ],
    },
  ],
};

const FORECAST: MultiSeriesForecastDto = {
  currency: "USD",
  start_date: "2026-07-14",
  horizon_days: 90,
  accounts: [
    {
      account_id: CHECKING.id,
      name: CHECKING.name,
      subtype: "checking",
      tier: "spendable",
      days: [
        { date: "2026-07-14", closing: band(841_255, 841_255, 841_255), events: [] },
        {
          date: "2026-07-20",
          closing: band(700_000, 750_000, 800_000),
          events: [
            {
              source_event_id: "evt-payroll",
              name: "Payroll",
              kind: "income",
              amount: usd(318_000),
              assumption_basis: { kind: "recurring_schedule", frequency: "biweekly" },
            },
          ],
        },
      ],
    },
  ],
  groups: [],
};

const CARD_FORECAST: CardStatementForecastDto = {
  account_id: CARD.id,
  account_name: CARD.name,
  currency: "USD",
  credit_limit_minor: 1_500_000,
  repayment_philosophy: "pay_statement_balance",
  estimate_basis: "card_history",
  estimate_mape_bps: 2_000,
  estimate_sample_cycles: 6,
  stored_statements: [],
  cycles: [
    {
      close_date: "2026-07-28",
      due_date: "2026-08-17",
      carried_opening_balance_minor: 0,
      known_charges_minor: 60_000,
      projected_variable_minor: 40_000,
      accrued_interest_minor: 0,
      statement_balance_minor: 291_044,
      minimum_due_minor: 2_910,
      full_pay_minor: 291_044,
      forecast_payment_minor: 291_044,
      statement_is_actual: false,
      is_closed: false,
    },
  ],
};

beforeEach(() => {
  vi.clearAllMocks();
  mocks.accountList.mockResolvedValue(ok([CHECKING, CARD]));
  mocks.accountUnexplained.mockResolvedValue(ok(null));
  mocks.cashFlowHistory.mockResolvedValue(ok(HISTORY));
  mocks.futureCashByAccount.mockResolvedValue(ok(FORECAST));
  mocks.cardStatementForecast.mockResolvedValue(ok([CARD_FORECAST]));
  mocks.transactionPage.mockResolvedValue(
    ok({
      rows: [
        {
          transaction_id: "t1",
          account_id: CHECKING.id,
          account_name: CHECKING.name,
          occurred_at: "2026-07-13T12:00:00Z",
          transaction_date: null,
          balance_after_minor: null,
          amount: usd(-4_387),
          memo: "TRADER JOES",
          counterparty: null,
          category_id: null,
          reviewed: true,
          note: null,
          tag_ids: [],
          split_count: 0,
          category_source: null,
          category_confidence_bps: null,
        },
        {
          transaction_id: "t2",
          account_id: CHECKING.id,
          account_name: CHECKING.name,
          occurred_at: "2026-07-12T12:00:00Z",
          transaction_date: null,
          balance_after_minor: null,
          amount: usd(-10_000),
          memo: "GAS STATION",
          counterparty: null,
          category_id: null,
          reviewed: true,
          note: null,
          tag_ids: [],
          split_count: 0,
          category_source: null,
          category_confidence_bps: null,
        },
      ],
      total: 2,
    }),
  );
});

describe("AccountDetailView", () => {
  // personal-cfo-i93n3.28: no phone table stays horizontal. The pinned Upcoming block has a stacked equivalent.
  it("stacks the activity on a phone: Upcoming and Posted labels, the projected event as a card, posted rows as cards", async () => {
    vi.stubGlobal("matchMedia", ((query: string) => ({
      matches: query === COMPACT_QUERY,
      media: query,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    })) as unknown as typeof window.matchMedia);
    try {
      renderWithClient(<AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />);
      const list = await screen.findByRole("list", { name: `Activity on ${CHECKING.name}` });
      expect(screen.queryByRole("table", { name: `Activity on ${CHECKING.name}` })).toBeNull();
      const items = within(list).getAllByRole("listitem");
      const texts = items.map((i) => i.textContent ?? "");
      // Order: the Upcoming label, the projected card, the Posted label, then the posted rows.
      const upcoming = texts.findIndex((t) => /^Upcoming/.test(t));
      const payroll = texts.findIndex((t) => /Payroll/.test(t));
      const posted = texts.findIndex((t) => /^Posted/.test(t));
      const trader = texts.findIndex((t) => /TRADER JOES/.test(t));
      expect(upcoming).toBeGreaterThanOrEqual(0);
      expect(upcoming).toBeLessThan(payroll);
      expect(payroll).toBeLessThan(posted);
      expect(posted).toBeLessThan(trader);
      // The projected card says Projected and carries labeled Date and Amount; a posted row's title is its description.
      expect(within(items[payroll]!).getByText("Projected")).toBeInTheDocument();
      expect([...items[payroll]!.querySelectorAll("dt")].map((d) => d.textContent)).toEqual(["Date", "Amount"]);
      const row = items[trader]!;
      expect([...row.querySelectorAll("dt")].map((d) => d.textContent)).toEqual(["Date", "Amount", "Balance"]);
      expect(row.firstElementChild!.textContent).toContain("TRADER JOES");
    } finally {
      vi.unstubAllGlobals();
    }
  });

  // personal-cfo-i93n3.28 slice 8: found by opening Account detail on the simulator at the largest text size (its balance row ran to 861 pt in a 402 pt
  // window): the figure is capped to the window width and its row wraps, long words break; desktop sizes are unchanged.
  it("reflows its balance row on a phone: the figure is capped to the window and the row, name and as-of line wrap (compact-only)", async () => {
    renderWithClient(<AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />);
    const name = await screen.findByRole("heading", { name: "Everyday Checking" });
    expect(name).toHaveClass("compact:[overflow-wrap:anywhere]");
    const figure = (await screen.findAllByText("$8,412.55"))[0]!;
    expect(figure).toHaveClass("text-4xl", "compact:text-[min(2.25rem,9vw)]", "compact:[overflow-wrap:anywhere]");
    expect(figure.parentElement).toHaveClass("compact:flex-wrap");
    expect(figure.parentElement).not.toHaveClass("flex-wrap");
    expect(screen.getByText(/manual account, you keep it current/)).toHaveClass("compact:[overflow-wrap:anywhere]");
  });

  it("renders a liquid account: balance, chart, upcoming event, and posted activity with a running balance", async () => {
    renderWithClient(
      <AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />,
    );
    expect(
      await screen.findByRole("heading", { name: "Everyday Checking" }),
    ).toBeInTheDocument();
    // Headline balance (shown sign = stored for an asset); it also appears as the
    // newest row's running balance, asserted below.
    expect((await screen.findAllByText("$8,412.55")).length).toBeGreaterThanOrEqual(1);
    // The hero chart names the plotted figure.
    expect(
      await screen.findByRole("img", { name: /Balance from .* realized history/i }),
    ).toBeInTheDocument();
    // Upcoming (projected) section shows the attributed forecast event…
    expect(await screen.findByText("Payroll")).toBeInTheDocument();
    // "Upcoming" appears as the section header (and again in the chart's marker legend).
    expect(screen.getAllByText("Upcoming").length).toBeGreaterThanOrEqual(1);
    // …and the posted row carries the walk-back running balance (= current balance
    // on the newest row).
    expect(await screen.findByText("TRADER JOES")).toBeInTheDocument();
    const cells = screen.getAllByText("$8,412.55");
    expect(cells.length).toBeGreaterThanOrEqual(2); // headline + newest row balance
    // The walk actually advances: the older row's balance = newest + |newest spend|
    // (841,255 − (−4,387) = 845,642), proving the accumulation direction.
    expect(screen.getByText("GAS STATION")).toBeInTheDocument();
    expect(screen.getByText("$8,456.42")).toBeInTheDocument();
  });

  // personal-cfo-4d8.35: the words say "Due soon", not only the tint. Today in this fixture is 2026-07-14.
  describe("the payment-due badge (the words carry the urgency)", () => {
    const withDue = (due_date: string) =>
      mocks.cardStatementForecast.mockResolvedValue(
        ok([{ ...CARD_FORECAST, cycles: [{ ...CARD_FORECAST.cycles[0]!, due_date }] }]),
      );

    it.each([
      ["2026-07-14", "Due soon · in 0 days"],
      ["2026-07-15", "Due soon · in 1 day"],
      ["2026-07-19", "Due soon · in 5 days"],
    ])("a payment due %s reads %s", async (due, words) => {
      withDue(due);
      renderWithClient(<AccountDetailView accountId={CARD.id} onBack={vi.fn()} />);
      expect(await screen.findByText(words)).toBeInTheDocument();
    });

    it("a payment 6 days away reads only 'in 6 days', without 'Due soon'", async () => {
      withDue("2026-07-20");
      renderWithClient(<AccountDetailView accountId={CARD.id} onBack={vi.fn()} />);
      expect(await screen.findByText("in 6 days")).toBeInTheDocument();
      expect(screen.queryByText(/Due soon/)).toBeNull();
    });

    it("a payment far away reads 'in <n> days'", async () => {
      renderWithClient(<AccountDetailView accountId={CARD.id} onBack={vi.fn()} />);
      expect(await screen.findByText("in 34 days")).toBeInTheDocument();
      expect(screen.queryByText(/Due soon/)).toBeNull();
    });

    it("shows no payment-due block, and no badge, when the card has no cycle", async () => {
      mocks.cardStatementForecast.mockResolvedValue(ok([{ ...CARD_FORECAST, cycles: [] }]));
      renderWithClient(<AccountDetailView accountId={CARD.id} onBack={vi.fn()} />);
      await screen.findByText(/Credit limit/);
      expect(screen.queryByText(/Payment due/)).toBeNull();
      expect(screen.queryByText(/Due soon/)).toBeNull();
      expect(screen.queryByText(/^in \d+ days?$/)).toBeNull();
    });

    it("shows no badge for a past due date", async () => {
      withDue("2026-07-10");
      renderWithClient(<AccountDetailView accountId={CARD.id} onBack={vi.fn()} />);
      await screen.findByText(/Payment due/);
      expect(screen.queryByText(/^in \d+ days?$/)).toBeNull();
      expect(screen.queryByText(/Due soon/)).toBeNull();
    });
  });

  it("renders a card: positive owed headline, stats strip, and upcoming statement + payment", async () => {
    renderWithClient(<AccountDetailView accountId={CARD.id} onBack={vi.fn()} />);
    expect(
      await screen.findByRole("heading", { name: "Venture X" }),
    ).toBeInTheDocument();
    // Owed shown positive (headline; may also appear as a row running balance).
    expect((await screen.findAllByText("$3,248.72")).length).toBeGreaterThanOrEqual(1);
    // Stats strip: estimated statement + due date + utilization.
    expect(await screen.findByText(/Statement balance \(est\.\)/)).toBeInTheDocument();
    expect(screen.getByText("$2,910.44")).toBeInTheDocument();
    expect(screen.getByText(/Payment due/)).toBeInTheDocument();
    expect(screen.getByText(/22% used/)).toBeInTheDocument();
    // Upcoming rows: the statement close (est.) and the payment.
    expect(screen.getByText("Statement closes (est.)")).toBeInTheDocument();
    expect(screen.getByText("Payment")).toBeInTheDocument();
    // The chart labels the owed figure.
    expect(
      screen.getByRole("img", { name: /Amount owed from .* realized history/i }),
    ).toBeInTheDocument();
  });

  it("switches accounts with the selector", async () => {
    renderWithClient(
      <AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />,
    );
    await screen.findByRole("heading", { name: "Everyday Checking" });
    fireEvent.change(screen.getByLabelText("Switch account"), {
      target: { value: CARD.id },
    });
    expect(
      await screen.findByRole("heading", { name: "Venture X" }),
    ).toBeInTheDocument();
    expect((await screen.findAllByText("$3,248.72")).length).toBeGreaterThanOrEqual(1);
  });

  it("shows the selected account's name as text under the switcher on a narrow card, because a native select cannot wrap (compact-only)", async () => {
    renderWithClient(<AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />);
    await screen.findByRole("heading", { name: "Everyday Checking" });
    const copy = screen.getByTestId("switch-account-value");
    expect(copy).toHaveTextContent("Everyday Checking");
    expect(copy).toHaveAttribute("aria-hidden", "true");
    expect(copy).toHaveClass("hidden", "compact:@max-[15rem]:block", "[overflow-wrap:anywhere]");
    expect(copy.parentElement).toHaveClass("@container");
    expect(screen.getByLabelText("Switch account").closest("label")).toHaveClass("compact:@max-[15rem]:flex-col");
    expect(screen.getByLabelText("Switch account").closest("label")).not.toHaveClass("flex-col");
    fireEvent.change(screen.getByLabelText("Switch account"), { target: { value: CARD.id } });
    expect(await screen.findByTestId("switch-account-value")).toHaveTextContent("Venture X");
  });

  it("opens the balance editor from the Edit button", async () => {
    renderWithClient(
      <AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />,
    );
    await screen.findByRole("heading", { name: "Everyday Checking" });
    fireEvent.click(screen.getByRole("button", { name: /Edit/ }));
    // SetBalanceModal's dialog opens for this account.
    expect(
      await screen.findByRole("dialog", { name: "Set balance for Everyday Checking" }),
    ).toBeInTheDocument();
  });

  it("shows the shared empty state when the account has no posted activity", async () => {
    mocks.transactionPage.mockResolvedValue(ok({ rows: [], total: 0 }));
    renderWithClient(
      <AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />,
    );
    expect(
      await screen.findByText("No posted transactions on this account yet."),
    ).toBeInTheDocument();
    // The projected block is pinned above it and survives an empty posted list.
    expect(screen.getByText("Payroll")).toBeInTheDocument();
  });

  it("shows an opening stamped with an instant on the viewer's local day (personal-cfo-fvanf)", async () => {
    vi.stubEnv("TZ", "America/Los_Angeles");
    try {
      expect(Intl.DateTimeFormat().resolvedOptions().timeZone).toBe("America/Los_Angeles");
      const row = (transaction_id: string, occurred_at: string) => ({
        transaction_id,
        account_id: CHECKING.id,
        account_name: CHECKING.name,
        occurred_at,
        transaction_date: null,
        balance_after_minor: null,
        amount: usd(-100),
        memo: transaction_id,
        counterparty: null,
        category_id: null,
        reviewed: true,
        note: null,
        tag_ids: [],
        split_count: 0,
        category_source: null,
        category_confidence_bps: null,
      });
      mocks.transactionPage.mockResolvedValue(
        ok({
          rows: [
            row("stored-opening", "2026-12-30T04:15:00.123456+00:00"),
            row("day-stamped-29", "2026-12-29T00:00:00+00:00"),
            row("day-stamped-30", "2026-12-30T00:00:00+00:00"),
          ],
          total: 3,
        }),
      );
      const day = (y: number, m: number, d: number) =>
        new Intl.DateTimeFormat(undefined, {
          year: "numeric",
          month: "short",
          day: "numeric",
        }).format(new Date(y, m - 1, d));
      renderWithClient(<AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />);
      await screen.findByText("stored-opening");
      const table = screen.getByRole("table", { name: "Activity on Everyday Checking" });
      const cells = Array.from(table.querySelectorAll("td"), (td) => td.textContent);
      expect(cells.filter((c) => c === day(2026, 12, 29))).toHaveLength(2);
      expect(cells.filter((c) => c === day(2026, 12, 30))).toHaveLength(1);
    } finally {
      vi.unstubAllEnvs();
    }
  });

  it("replaces the posted rows with an error rather than claiming there are none", async () => {
    // Before the DataTable migration the error rendered ABOVE the table while the body
    // still read "No posted transactions on this account yet" — which says "there are
    // none" when the truth is "we could not load them" (personal-cfo-wxy7).
    mocks.transactionPage.mockRejectedValue(new Error("nope"));
    renderWithClient(
      <AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />,
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not load transactions.",
    );
    expect(
      screen.queryByText("No posted transactions on this account yet."),
    ).not.toBeInTheDocument();
  });

  it("titles a posted row by its memo, then payee, then note", async () => {
    const posted = (
      id: string,
      memo: string | null,
      counterparty: string | null,
      note: string | null,
    ) => ({
      transaction_id: id,
      account_id: CHECKING.id,
      account_name: CHECKING.name,
      amount: usd(-1_000),
      occurred_at: "2026-07-13T00:00:00Z",
      memo,
      counterparty,
      note,
      tag_ids: [],
    });
    mocks.transactionPage.mockResolvedValue(
      ok({
        rows: [
          posted("txn-note", null, null, "Coffee with Sam"),
          posted("txn-memo", "TRADER JOES", null, "split with roommate"),
          posted("txn-payee", null, "City Water", "quarterly"),
          posted("txn-blank", null, null, null),
        ],
        total: 4,
      }),
    );
    renderWithClient(
      <AccountDetailView accountId={CHECKING.id} onBack={vi.fn()} />,
    );
    // The payee row proves the posted page has landed before anything is judged.
    const payee = await screen.findByText("City Water");
    const activity = screen.getByRole("table", {
      name: "Activity on Everyday Checking",
    });
    expect(activity).toContainElement(payee);
    expect(activity).toContainElement(screen.getByText("TRADER JOES"));
    expect(activity).toContainElement(screen.getByText("Coffee with Sam"));
    expect(screen.queryByText("split with roommate")).not.toBeInTheDocument();
    expect(screen.queryByText("quarterly")).not.toBeInTheDocument();
    // getByText throws on a second match, so only the row with nothing falls back.
    expect(activity).toContainElement(screen.getByText("Transaction"));
  });

  it("shows a not-found state for an unknown account", async () => {
    renderWithClient(<AccountDetailView accountId="nope" onBack={vi.fn()} />);
    expect(await screen.findByText("Account not found")).toBeInTheDocument();
  });

  describe("Explain with transactions reads what is actually left (personal-cfo-4d8.64)", () => {
    const REMAINING = "Remaining to reconcile";
    const outcome = (plug: number) =>
      ok({
        balance: usd(200_000),
        unexplained: plug === 0 ? null : usd(plug),
      });
    const reconciled = () => screen.queryByText(/reconciled/i);

    async function explain(accountId: string, plug: number) {
      mocks.assertBalance.mockResolvedValue(outcome(plug));
      renderWithClient(<AccountDetailView accountId={accountId} onBack={vi.fn()} />);
      await screen.findByRole("button", { name: /Edit/ });
      fireEvent.click(screen.getByRole("button", { name: /Edit/ }));
      fireEvent.click(await screen.findByRole("button", { name: /^set balance$/i }));
      fireEvent.click(await screen.findByRole("button", { name: "Explain with transactions" }));
      await screen.findByText("Record the transactions that explain the difference.");
    }

    it.each([
      ["a cash account", CHECKING.id, 5_000],
      ["a credit account", CARD.id, -5_000],
    ])(
      "%s: a nonzero residual shows what remains, keeps the entry path, and never says Reconciled",
      async (_name, id, plug) => {
        mocks.accountUnexplained.mockResolvedValue(ok(usd(plug)));
        await explain(id, plug);
        expect(await screen.findByText(/\$50\.00/)).toBeInTheDocument();
        expect(reconciled()).toBeNull();
        expect(screen.getByRole("button", { name: /add & new/i })).toBeInTheDocument();
        expect(mocks.accountUnexplained).toHaveBeenCalledTimes(1);
        expect(mocks.accountUnexplained).toHaveBeenCalledWith(id);
        // The only assertion is the one just made: opening the modal adds none.
        expect(mocks.assertBalance).toHaveBeenCalledTimes(1);
      },
    );

    it("nothing is claimed while the residual is still being read", async () => {
      mocks.accountUnexplained.mockReturnValue(new Promise(() => {}));
      await explain(CHECKING.id, 5_000);
      expect(reconciled()).toBeNull();
      expect(screen.getByText(REMAINING).parentElement).toHaveTextContent("—");
      expect(screen.getByRole("button", { name: /add & new/i })).toBeInTheDocument();
    });

    it("a residual of nothing, read from the host, is the only thing that says Reconciled", async () => {
      mocks.accountUnexplained.mockResolvedValue(ok(null));
      await explain(CHECKING.id, 5_000);
      expect(await screen.findByText(/reconciled/i)).toBeInTheDocument();
    });

    it("a failed read claims nothing: the approved sentence and Retry show, and Retry reads again", async () => {
      mocks.accountUnexplained.mockRejectedValueOnce(new Error("connection lost"));
      await explain(CHECKING.id, 5_000);
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "Couldn’t check what is left to explain.",
      );
      expect(reconciled()).toBeNull();
      mocks.accountUnexplained.mockResolvedValue(ok(usd(5_000)));
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
      expect(await screen.findByText(/\$50\.00/)).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
      expect(reconciled()).toBeNull();
    });

    it("a read the host refuses shows its reason with Retry, and never claims Reconciled", async () => {
      mocks.accountUnexplained.mockResolvedValueOnce({ status: "error", error: "VaultLocked" });
      await explain(CHECKING.id, 5_000);
      const alert = await screen.findByRole("alert");
      expect(alert).toHaveTextContent(/locked/i);
      expect(alert).not.toHaveTextContent("Couldn’t check what is left to explain.");
      expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
      expect(reconciled()).toBeNull();
      expect(screen.getByRole("button", { name: /add & new/i })).toBeInTheDocument();
    });

    it("the Retry state: it says Retrying… and stays disabled, a failed retry keeps the message, a good one shows the residual", async () => {
      mocks.accountUnexplained.mockRejectedValueOnce(new Error("connection lost"));
      await explain(CHECKING.id, 5_000);
      await screen.findByRole("button", { name: "Retry" });

      // Pressed: the button reads Retrying… and cannot be pressed again; the message stays up.
      let fail: (reason: unknown) => void = () => {};
      mocks.accountUnexplained.mockReturnValueOnce(
        new Promise((_resolve, reject) => (fail = reject)),
      );
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
      const retrying = await screen.findByRole("button", { name: "Retrying…" });
      expect(retrying).toBeDisabled();
      expect(screen.getByRole("alert")).toHaveTextContent("Couldn’t check what is left to explain.");
      expect(mocks.accountUnexplained).toHaveBeenCalledTimes(2);

      // The retry fails too: the same message and a live Retry again; still nothing claimed.
      await act(async () => fail(new Error("connection lost")));
      expect(await screen.findByRole("button", { name: "Retry" })).toBeEnabled();
      expect(screen.getByRole("alert")).toHaveTextContent("Couldn’t check what is left to explain.");
      expect(reconciled()).toBeNull();

      // A retry that succeeds shows the residual and drops the alert.
      mocks.accountUnexplained.mockResolvedValueOnce(ok(usd(2_500)));
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
      expect(await screen.findByText(/\$25\.00/)).toBeInTheDocument();
      expect(screen.queryByRole("alert")).toBeNull();
      expect(screen.queryByRole("button", { name: /Retry/ })).toBeNull();
      expect(reconciled()).toBeNull();
    });

    it("recording a transaction reads the residual again; Reconciled only once that read says nothing remains", async () => {
      mocks.recordTransaction.mockResolvedValue(ok({ op_seq: 1, replayed: false }));
      mocks.accountUnexplained.mockResolvedValueOnce(ok(usd(5_000)));
      await explain(CHECKING.id, 5_000);
      await screen.findByText(/\$50\.00/);
      fireEvent.change(screen.getByLabelText("Amount"), { target: { value: "50" } });
      mocks.accountUnexplained.mockResolvedValueOnce(ok(null));
      fireEvent.click(screen.getByRole("button", { name: /add & new/i }));
      await waitFor(() => expect(mocks.recordTransaction).toHaveBeenCalledTimes(1));
      expect(await screen.findByText(/reconciled/i)).toBeInTheDocument();
      expect(mocks.accountUnexplained).toHaveBeenCalledTimes(2);
    });
  });
});
