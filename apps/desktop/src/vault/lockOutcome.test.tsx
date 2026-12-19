import { useState } from "react";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";

import type { IpcError, VaultStatusDto } from "@/bindings";
import { useVault, VaultProvider, type LockOutcome } from "./useVault";

// personal-cfo-7ie.24: a lock attempt that ends in an error is reconciled against the engine's own
// status, so the screen and the query cache follow the vault instead of a stale "unlocked". Real
// provider, mocked bindings, deferred promises to control the order replies arrive in.

const mocks = vi.hoisted(() => ({
  vaultStatus: vi.fn(),
  listVaults: vi.fn(),
  lockVault: vi.fn(),
  unlockVault: vi.fn(),
}));
vi.mock("@/bindings", () => ({
  commands: {
    vaultStatus: mocks.vaultStatus,
    listVaults: mocks.listVaults,
    lockVault: mocks.lockVault,
    unlockVault: mocks.unlockVault,
  },
}));

const unlocked: VaultStatusDto = { state: "Unlocked", account_count: 3 };
const locked: VaultStatusDto = { state: "Locked", account_count: null };
const recovery: VaultStatusDto = { state: "CorruptNeedsRecovery", account_count: null };
const busy: IpcError = { Persistence: "synthetic checkpoint busy" };
const statusError: IpcError = { Persistence: "synthetic status refused" };
const unavailable: IpcError = { Unavailable: "The vault service is unavailable." };

const ok = <T,>(data: T) => ({ status: "ok", data }) as const;
const fail = (error: IpcError) => ({ status: "error", error }) as const;

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

// What each press of a probe control resolved to, in the order the presses finished.
let lockResults: Array<IpcError | null> = [];
let checkedResults: LockOutcome[] = [];

// The Lock control copies the app shell's pattern (set a flag, await, clear the flag); the Check
// control reads the new outcome; Unlock puts the vault back to unlocked.
function Probe() {
  const { status, loadError, lockVault, lockVaultChecked, unlockVault } = useVault();
  const [locking, setLocking] = useState(false);
  return (
    <div>
      <div data-testid="state">{status?.state ?? "loading"}</div>
      <div data-testid="load-error">{loadError ?? "none"}</div>
      <button
        disabled={locking}
        onClick={async () => {
          setLocking(true);
          lockResults.push(await lockVault());
          setLocking(false);
        }}
      >
        Lock
      </button>
      <button
        onClick={async () => {
          checkedResults.push(await lockVaultChecked());
        }}
      >
        Check
      </button>
      <button onClick={() => void unlockVault("synthetic-password")}>Unlock</button>
    </div>
  );
}

const seed = { secret: "cached financial data" };

async function setup() {
  mocks.vaultStatus.mockResolvedValueOnce(ok(unlocked));
  const client = new QueryClient();
  client.setQueryData(["balances"], seed);
  render(
    <QueryClientProvider client={client}>
      <VaultProvider>
        <Probe />
      </VaultProvider>
    </QueryClientProvider>,
  );
  await waitFor(() => expect(state()).toHaveTextContent("Unlocked"));
  return client;
}

const state = () => screen.getByTestId("state");
const press = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
const lockButton = () => screen.getByRole("button", { name: /^lock/i });

function setVisibility(value: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", { configurable: true, value });
  act(() => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

beforeEach(() => {
  mocks.vaultStatus.mockReset();
  mocks.lockVault.mockReset();
  mocks.unlockVault.mockReset();
  mocks.listVaults.mockReset();
  mocks.listVaults.mockResolvedValue(ok({ vaults: [], restore_recovery_status: "clear" }));
  lockResults = [];
  checkedResults = [];
  setVisibility("visible");
});

describe("lock outcome", () => {
  test("P1 a lock that succeeds keeps today's behavior: locked, cache cleared, no re-read", async () => {
    mocks.lockVault.mockResolvedValue(ok(locked));
    const client = await setup();

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));

    expect(lockResults[0]).toBeNull();
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
    expect(mocks.lockVault).toHaveBeenCalledTimes(1);
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(1);
  });

  test("P2 a typed lock error from a vault that is locked shows it locked and drops the cache", async () => {
    mocks.lockVault.mockResolvedValue(fail(busy));
    const client = await setup();
    mocks.vaultStatus.mockResolvedValueOnce(ok(locked));

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));

    expect(lockResults[0]).toBeNull();
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
    expect(lockButton()).toBeEnabled();
  });

  test("P3 a lock call that throws, from a vault that is locked, ends the same way", async () => {
    mocks.lockVault.mockRejectedValue(new Error("synthetic call failure"));
    const client = await setup();
    mocks.vaultStatus.mockResolvedValueOnce(ok(locked));

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));

    expect(lockResults[0]).toBeNull();
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
    expect(lockButton()).toBeEnabled();
  });

  test("P4 a vault still unlocked is never reported locked, and the lock can be retried", async () => {
    mocks.lockVault.mockResolvedValueOnce(fail(busy)).mockResolvedValueOnce(fail(busy));
    const client = await setup();
    mocks.vaultStatus.mockResolvedValueOnce(ok(unlocked)).mockResolvedValueOnce(ok(unlocked));

    press("Check");
    await waitFor(() => expect(checkedResults).toHaveLength(1));
    expect(checkedResults[0]).toBe("open");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(2);

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));
    expect(lockResults[0]).toEqual(busy);
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);
    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(lockButton()).toBeEnabled();

    mocks.lockVault.mockResolvedValueOnce(ok(locked));
    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(2));
    expect(lockResults[1]).toBeNull();
    expect(mocks.lockVault).toHaveBeenCalledTimes(3);
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("P5 a lock error and a refused status read is unknown, and nothing is stranded", async () => {
    mocks.lockVault.mockResolvedValue(fail(busy));
    const client = await setup();
    mocks.vaultStatus.mockResolvedValue(fail(statusError));

    press("Check");
    await waitFor(() => expect(checkedResults).toHaveLength(1));
    expect(checkedResults[0]).toBe("unknown");

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));
    expect(lockResults[0]).toEqual(busy);
    expect(state()).toHaveTextContent("Unlocked");
    expect(screen.getByTestId("load-error")).toHaveTextContent("none");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(lockButton()).toBeEnabled();
  });

  test("P6 a lock call and a status read that both throw resolve, as unknown", async () => {
    mocks.lockVault.mockRejectedValue(new Error("synthetic call failure"));
    const client = await setup();
    mocks.vaultStatus.mockRejectedValue(new Error("synthetic read failure"));

    press("Check");
    await waitFor(() => expect(checkedResults).toHaveLength(1));
    expect(checkedResults[0]).toBe("unknown");

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));
    expect(lockResults[0]).toEqual(unavailable);
    expect(state()).toHaveTextContent("Unlocked");
    expect(screen.getByTestId("load-error")).toHaveTextContent("none");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(lockButton()).toBeEnabled();
  });

  test("P7 a lock error followed by a state that is neither shows that state and drops the cache", async () => {
    mocks.lockVault.mockResolvedValue(fail(busy));
    const client = await setup();
    mocks.vaultStatus.mockResolvedValueOnce(ok(recovery)).mockResolvedValueOnce(ok(recovery));

    press("Lock");
    await waitFor(() => expect(lockResults).toHaveLength(1));
    expect(lockResults[0]).toEqual(busy);
    expect(state()).toHaveTextContent("CorruptNeedsRecovery");
    expect(client.getQueryData(["balances"])).toBeUndefined();

    press("Check");
    await waitFor(() => expect(checkedResults).toHaveLength(1));
    expect(checkedResults[0]).toBe("unknown");
    expect(state()).toHaveTextContent("CorruptNeedsRecovery");
  });

  test("P8 a re-read that arrives after newer state is discarded", async () => {
    mocks.lockVault.mockResolvedValue(fail(busy));
    mocks.unlockVault.mockResolvedValue(ok(unlocked));
    const client = await setup();
    const heldReread = deferred<ReturnType<typeof ok<VaultStatusDto>>>();
    mocks.vaultStatus.mockReturnValueOnce(heldReread.promise);

    press("Check");
    await waitFor(() => expect(mocks.vaultStatus).toHaveBeenCalledTimes(2));

    mocks.vaultStatus.mockResolvedValueOnce(ok(locked));
    setVisibility("visible");
    await waitFor(() => expect(state()).toHaveTextContent("Locked"));
    expect(client.getQueryData(["balances"])).toBeUndefined();

    press("Unlock");
    await waitFor(() => expect(state()).toHaveTextContent("Unlocked"));
    client.setQueryData(["balances"], seed);

    heldReread.resolve(ok(locked));
    await waitFor(() => expect(checkedResults).toHaveLength(1));

    expect(checkedResults[0]).toBe("unknown");
    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
  });

  test("P9 a host re-read that arrives after newer state is discarded", async () => {
    mocks.lockVault.mockResolvedValue(ok(locked));
    mocks.unlockVault.mockResolvedValue(ok(unlocked));
    const client = await setup();
    const heldRead = deferred<ReturnType<typeof ok<VaultStatusDto>>>();
    mocks.vaultStatus.mockReturnValueOnce(heldRead.promise);

    setVisibility("visible");
    await waitFor(() => expect(mocks.vaultStatus).toHaveBeenCalledTimes(2));

    press("Lock");
    await waitFor(() => expect(state()).toHaveTextContent("Locked"));
    press("Unlock");
    await waitFor(() => expect(state()).toHaveTextContent("Unlocked"));
    client.setQueryData(["balances"], seed);

    heldRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
  });

  test("P10 two lock attempts in flight each get their own answer", async () => {
    const first = deferred<ReturnType<typeof ok<VaultStatusDto>>>();
    const second = deferred<ReturnType<typeof fail>>();
    mocks.lockVault.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const client = await setup();
    mocks.vaultStatus.mockResolvedValueOnce(ok(locked));

    press("Lock");
    press("Check");
    expect(mocks.lockVault).toHaveBeenCalledTimes(2);

    first.resolve(ok(locked));
    await waitFor(() => expect(lockResults).toHaveLength(1));
    second.resolve(fail(busy));
    await waitFor(() => expect(checkedResults).toHaveLength(1));

    expect(lockResults[0]).toBeNull();
    expect(checkedResults[0]).toBe("locked");
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("P11 a host re-read that lands while the lock command is held does not hide a confirmed lock", async () => {
    const held = deferred<ReturnType<typeof fail>>();
    mocks.lockVault.mockReturnValueOnce(held.promise);
    const client = await setup();
    mocks.vaultStatus.mockResolvedValueOnce(ok(locked));

    press("Check");
    expect(mocks.lockVault).toHaveBeenCalledTimes(1);

    setVisibility("visible");
    await waitFor(() => expect(state()).toHaveTextContent("Locked"));

    mocks.vaultStatus.mockResolvedValueOnce(ok(locked));
    held.resolve(fail(busy));
    await waitFor(() => expect(checkedResults).toHaveLength(1));

    expect(checkedResults[0]).toBe("locked");
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });
});

// personal-cfo-7ie.24: a host re-read that is out of date stores nothing, but it still must not
// leave read-models cached behind a status that already says the vault is not unlocked.
function RereadProbe() {
  const { status, refresh, lockVaultChecked } = useVault();
  return (
    <div>
      <div data-testid="state">{status?.state ?? "loading"}</div>
      <button onClick={() => void refresh()}>Reread</button>
      <button
        onClick={async () => {
          checkedResults.push(await lockVaultChecked());
        }}
      >
        Check
      </button>
    </div>
  );
}

async function setupReread() {
  mocks.vaultStatus.mockResolvedValueOnce(ok(unlocked));
  const client = new QueryClient();
  client.setQueryData(["balances"], seed);
  render(
    <QueryClientProvider client={client}>
      <VaultProvider>
        <RereadProbe />
      </VaultProvider>
    </QueryClientProvider>,
  );
  await waitFor(() => expect(state()).toHaveTextContent("Unlocked"));
  return client;
}

type HeldStatus = ReturnType<typeof deferred<ReturnType<typeof ok<VaultStatusDto>>>>;

describe("a host re-read that is out of date", () => {
  test("S1 a status re-read stores Locked, then the host re-read issued after it lands: cache dropped", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus.mockReturnValueOnce(reread.promise).mockReturnValueOnce(hostRead.promise);

    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(2);
    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(locked));
    await waitFor(() => expect(state()).toHaveTextContent("Locked"));
    expect(client.getQueryData(["balances"])).toEqual(seed);
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("S2 the same two replies in one step, before the screen has re-rendered: cache dropped", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus.mockReturnValueOnce(reread.promise).mockReturnValueOnce(hostRead.promise);

    press("Reread");
    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(locked));
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("S3 an out-of-date host re-read never replaces a newer state, and the cache is dropped", async () => {
    const client = await setupReread();
    const hostRead: HeldStatus = deferred();
    const reread: HeldStatus = deferred();
    mocks.vaultStatus.mockReturnValueOnce(hostRead.promise).mockReturnValueOnce(reread.promise);

    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(2);
    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(recovery));
    await waitFor(() => expect(state()).toHaveTextContent("CorruptNeedsRecovery"));
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("CorruptNeedsRecovery");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("S4 an out-of-date host re-read changes nothing when the newer status is Unlocked", async () => {
    const client = await setupReread();
    const hostRead: HeldStatus = deferred();
    const reread: HeldStatus = deferred();
    mocks.vaultStatus.mockReturnValueOnce(hostRead.promise).mockReturnValueOnce(reread.promise);

    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(2);
    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
  });

  test("S5 an out-of-date host re-read stores nothing, so a lock re-read issued after it is still followed", async () => {
    const heldLock = deferred<ReturnType<typeof fail>>();
    mocks.lockVault.mockReturnValueOnce(heldLock.promise);
    const client = await setupReread();
    const hostRead: HeldStatus = deferred();
    const reread: HeldStatus = deferred();
    const lockReread: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(hostRead.promise)
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(lockReread.promise);

    press("Check");
    expect(mocks.lockVault).toHaveBeenCalledTimes(1);
    setVisibility("visible");
    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(recovery));
    await waitFor(() => expect(state()).toHaveTextContent("CorruptNeedsRecovery"));
    heldLock.resolve(fail(busy));
    await waitFor(() => expect(mocks.vaultStatus).toHaveBeenCalledTimes(4));
    hostRead.resolve(ok(locked));
    await settle();
    expect(state()).toHaveTextContent("CorruptNeedsRecovery");

    lockReread.resolve(ok(locked));
    await waitFor(() => expect(checkedResults).toHaveLength(1));

    expect(checkedResults[0]).toBe("locked");
    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });
});

// personal-cfo-7ie.24: when a host re-read says the vault is not unlocked but a status stored while
// it was in flight says Unlocked, the two cannot be ordered, so the status is read once more.
describe("a host re-read behind a stored Unlocked", () => {
  test("Q1 an older status re-read stores Unlocked, then the host re-read issued after it says Locked: locked, cache dropped", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(hostRead.promise)
      .mockResolvedValueOnce(ok(locked));

    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(2);
    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(unlocked));
    await settle();
    expect(state()).toHaveTextContent("Unlocked");
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("Q2 the same two replies in one step: locked, cache dropped", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(hostRead.promise)
      .mockResolvedValueOnce(ok(locked));

    press("Reread");
    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(unlocked));
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("Q3 a command issued before the host re-read stores Unlocked, then the host re-read says Locked: locked, cache dropped", async () => {
    const heldUnlock = deferred<ReturnType<typeof ok<VaultStatusDto>>>();
    mocks.unlockVault.mockReturnValueOnce(heldUnlock.promise);
    const client = await setup();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus.mockReturnValueOnce(hostRead.promise).mockResolvedValueOnce(ok(locked));

    press("Unlock");
    expect(mocks.unlockVault).toHaveBeenCalledTimes(1);
    setVisibility("visible");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(2);

    heldUnlock.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Locked");
    expect(client.getQueryData(["balances"])).toBeUndefined();
  });

  test("Q4 the second read says Unlocked: nothing changes, and it is the only extra read", async () => {
    const client = await setupReread();
    const hostRead: HeldStatus = deferred();
    const reread: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(hostRead.promise)
      .mockReturnValueOnce(reread.promise)
      .mockResolvedValueOnce(ok(unlocked))
      .mockResolvedValue(ok(locked));

    setVisibility("visible");
    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(3);

    reread.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(4);
  });

  test("Q5 the second read is itself out of date behind a newer Unlocked: nothing stored, no third read", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    const secondRead: HeldStatus = deferred();
    const laterReread: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(hostRead.promise)
      .mockReturnValueOnce(secondRead.promise)
      .mockReturnValueOnce(laterReread.promise)
      .mockResolvedValue(ok(locked));

    press("Reread");
    setVisibility("visible");
    reread.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await waitFor(() => expect(mocks.vaultStatus).toHaveBeenCalledTimes(4));

    press("Reread");
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(5);
    laterReread.resolve(ok(unlocked));
    await settle();
    secondRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(5);
  });

  test("Q6 the second read is out of date behind a newer state that is not Unlocked: that state stays, cache dropped", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    const secondRead: HeldStatus = deferred();
    const laterReread: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(hostRead.promise)
      .mockReturnValueOnce(secondRead.promise)
      .mockReturnValueOnce(laterReread.promise)
      .mockResolvedValue(ok(locked));

    press("Reread");
    setVisibility("visible");
    reread.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await waitFor(() => expect(mocks.vaultStatus).toHaveBeenCalledTimes(4));

    press("Reread");
    laterReread.resolve(ok(recovery));
    await waitFor(() => expect(state()).toHaveTextContent("CorruptNeedsRecovery"));
    secondRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("CorruptNeedsRecovery");
    expect(client.getQueryData(["balances"])).toBeUndefined();
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(5);
  });

  test("Q7 the second read returns a typed error: the screen stays as it is", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(hostRead.promise)
      .mockResolvedValueOnce(fail(statusError))
      .mockResolvedValue(ok(locked));

    press("Reread");
    setVisibility("visible");
    reread.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(4);
  });

  test("Q8 the second read throws: the screen stays as it is", async () => {
    const client = await setupReread();
    const reread: HeldStatus = deferred();
    const hostRead: HeldStatus = deferred();
    mocks.vaultStatus
      .mockReturnValueOnce(reread.promise)
      .mockReturnValueOnce(hostRead.promise)
      .mockRejectedValueOnce(new Error("synthetic read failure"))
      .mockResolvedValue(ok(locked));

    press("Reread");
    setVisibility("visible");
    reread.resolve(ok(unlocked));
    await settle();
    hostRead.resolve(ok(locked));
    await settle();

    expect(state()).toHaveTextContent("Unlocked");
    expect(client.getQueryData(["balances"])).toEqual(seed);
    expect(mocks.vaultStatus).toHaveBeenCalledTimes(4);
  });
});
