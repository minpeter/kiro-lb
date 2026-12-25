import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Account, Overview, RequestLogPage, RequestRate } from "./types";

const realSetTimeout = globalThis.setTimeout;
const realClearTimeout = globalThis.clearTimeout;

type Effect = () => void | (() => void);
type Timer = () => Promise<void>;

interface Harness {
  effects: Effect[];
  stateIndex: number;
  stateOverrides: Record<number, unknown>;
  refs: { current: unknown }[];
  refIndex: number;
  latestAccounts: Account[];
  latestOverview?: Overview;
  latestLogs?: RequestLogPage;
  latestRate?: RequestRate;
  latestLoading?: boolean;
  latestAuth?: boolean;
  latestMutating?: boolean;
  latestError?: string;
  latestConnectionError?: string | null;
  latestActionError?: string | null;
  latestLogsLoading?: boolean;
  latestCheckingUpdates?: boolean;
  timers: Timer[];
  timerDelays: number[];
  api: {
    accounts: ReturnType<typeof vi.fn>;
    apiKeys: ReturnType<typeof vi.fn>;
    keyUsage: ReturnType<typeof vi.fn>;
    accountTokenUsage: ReturnType<typeof vi.fn>;
    deleteAccount: ReturnType<typeof vi.fn>;
    login: ReturnType<typeof vi.fn>;
    logout: ReturnType<typeof vi.fn>;
    overview: ReturnType<typeof vi.fn>;
    requestLogs: ReturnType<typeof vi.fn>;
    requestRate: ReturnType<typeof vi.fn>;
    checkForUpdates: ReturnType<typeof vi.fn>;
    installUpdate: ReturnType<typeof vi.fn>;
  };
}

const harness = vi.hoisted((): Harness => ({
  effects: [],
  stateIndex: 0,
  stateOverrides: {},
  refs: [],
  refIndex: 0,
  latestAccounts: [],
  latestOverview: undefined,
  latestLogs: undefined,
  latestRate: undefined,
  latestLoading: undefined,
  latestAuth: undefined,
  latestMutating: undefined,
  latestError: undefined,
  latestConnectionError: undefined,
  latestActionError: undefined,
  timers: [],
  timerDelays: [],
  api: {
    accounts: vi.fn(),
    apiKeys: vi.fn(),
    keyUsage: vi.fn(),
    accountTokenUsage: vi.fn(),
    deleteAccount: vi.fn(),
    login: vi.fn(),
    logout: vi.fn(),
    overview: vi.fn(),
    requestLogs: vi.fn(),
    requestRate: vi.fn(),
    checkForUpdates: vi.fn(),
    installUpdate: vi.fn(),
  },
}));

const isAccountArray = (value: unknown): value is Account[] =>
  Array.isArray(value) && value.every((account) => typeof account === "object" && account !== null && "id" in account);

// The hook's useState calls are identified by call order, so these indices must
// track use-dashboard.ts. Named rather than inlined as magic numbers: adding a
// state above one of them shifts every index below, which is exactly how the
// accountTokenUsage state broke this file.
const STATE_OVERVIEW = 0;
const STATE_ACCOUNTS = 1;
const STATE_LOGS = 5;
const STATE_RATE = 6;
const STATE_IS_LOADING = 11;
// Forced true so the live-polling effect registers its interval; the hook only
// polls once authenticated. Previously the literal 12, which the new
// accountTokenUsage state shifted to 13.
const STATE_IS_AUTHENTICATED = 13;
const STATE_IS_MUTATING = 14;
const STATE_IS_LOGS_LOADING = 12;
const STATE_ERROR = 15;
// New states are appended at the end of the hook precisely so the indices
// above stay put.
const STATE_CONNECTION_ERROR = 16;
const STATE_ACTION_ERROR = 17;
const STATE_IS_CHECKING_UPDATES = 21;

vi.mock("react", () => {
  const useEffect = (effect: Effect) => {
    harness.effects.push(effect);
  };
  const useRef = <T,>(initial: T): { current: T } => {
    const index = harness.refIndex++;
    return (harness.refs[index] ??= { current: initial }) as { current: T };
  };
  function useState<T>(initial: T): [T, (value: T) => void];
  function useState(initial: unknown): [unknown, (value: unknown) => void] {
    const index = harness.stateIndex++;
    const current = index in harness.stateOverrides ? harness.stateOverrides[index] : index === STATE_IS_AUTHENTICATED ? true : initial;
    return [current, (value: unknown) => {
      if (index === STATE_OVERVIEW) harness.latestOverview = value as Overview;
      if (index === STATE_ACCOUNTS && isAccountArray(value)) harness.latestAccounts = value;
      if (index === STATE_LOGS) harness.latestLogs = value as RequestLogPage;
      if (index === STATE_RATE) harness.latestRate = value as RequestRate;
      if (index === STATE_IS_LOADING) harness.latestLoading = value as boolean;
      if (index === STATE_IS_AUTHENTICATED) harness.latestAuth = value as boolean;
      if (index === STATE_IS_MUTATING) harness.latestMutating = value as boolean;
      if (index === STATE_ERROR) harness.latestError = value as string;
      if (index === STATE_CONNECTION_ERROR) harness.latestConnectionError = value as string | null;
      if (index === STATE_ACTION_ERROR) harness.latestActionError = value as string | null;
      if (index === STATE_IS_LOGS_LOADING) harness.latestLogsLoading = value as boolean;
      if (index === STATE_IS_CHECKING_UPDATES) harness.latestCheckingUpdates = value as boolean;
    }];
  }
  return { useCallback: <T,>(callback: T) => callback, useEffect, useRef, useState };
});

const mocked = vi.hoisted(() => {
  class DashboardApiError extends Error {
    readonly status: number;
    constructor(message: string, status: number) {
      super(message);
      this.name = "DashboardApiError";
      this.status = status;
    }
  }
  return { DashboardApiError };
});
const { DashboardApiError } = mocked;

vi.mock("./api", () => ({
  AUTH_REQUIRED: "Authentication required",
  DashboardApiError: mocked.DashboardApiError,
  dashboardApi: harness.api,
}));

import { useDashboard } from "./use-dashboard";

const accounts = (ids: string[]): { accounts: Account[] } => ({
  accounts: ids.map((id) => ({
    id,
    initialized: true,
    routingState: "available",
    eligibleInSeconds: 0,
    requests: 0,
    failures: 0,
    cooldownSeconds: 0,
    deletable: true,
  })),
});

const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
};

const awaitCompletion = <T,>(completion: Promise<T>, timeoutMs: number): Promise<T> =>
  new Promise((resolve, reject) => {
    const timeout = realSetTimeout(
      () => reject(new Error(`Timed out waiting for refresh completion after ${timeoutMs}ms`)),
      timeoutMs,
    );
    void completion.then(
      (value) => {
        realClearTimeout(timeout);
        resolve(value);
      },
      (cause: unknown) => {
        realClearTimeout(timeout);
        reject(cause);
      },
    );
  });

const logs: RequestLogPage = { logs: [], total: 0, limit: 25, offset: 0, hasMore: false };

describe("useDashboard", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    harness.effects = [];
    harness.stateIndex = 0;
    harness.stateOverrides = {};
    harness.refs = [];
    harness.refIndex = 0;
    harness.latestAccounts = [];
    harness.latestOverview = undefined;
    harness.latestLogs = undefined;
    harness.latestRate = undefined;
    harness.latestLoading = undefined;
    harness.latestAuth = undefined;
    harness.latestMutating = undefined;
    harness.latestError = undefined;
    harness.latestConnectionError = undefined;
    harness.latestActionError = undefined;
    harness.latestCheckingUpdates = undefined;
    harness.timers = [];
    harness.timerDelays = [];
    Object.values(harness.api).forEach((method) => method.mockReset());
    harness.api.requestLogs.mockResolvedValue(logs);
    vi.stubGlobal("document", { visibilityState: "visible", querySelector: vi.fn().mockReturnValue(null) });
    vi.stubGlobal("window", {
      location: { reload: vi.fn() },
      clearTimeout: vi.fn(),
      setTimeout: (callback: Timer, delay?: number) => {
        harness.timers.push(callback);
        harness.timerDelays.push(delay ?? 0);
        return harness.timers.length;
      },
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("keeps the latest accounts, overview, and rate when an older live refresh settles last", async () => {
    const staleAccounts = deferred<{ accounts: Account[] }>();
    const freshAccounts = deferred<{ accounts: Account[] }>();
    const staleOverview = deferred<Overview>();
    const freshOverview = deferred<Overview>();
    const staleRate = deferred<RequestRate>();
    const freshRate = deferred<RequestRate>();
    const staleUsage = deferred<{ usage: object }>();
    const freshUsage = deferred<{ usage: object }>();

    harness.api.accounts.mockReturnValueOnce(staleAccounts.promise).mockReturnValueOnce(freshAccounts.promise);
    harness.api.overview.mockReturnValueOnce(staleOverview.promise).mockReturnValueOnce(freshOverview.promise);
    harness.api.requestRate.mockReturnValueOnce(staleRate.promise).mockReturnValueOnce(freshRate.promise);
    harness.api.keyUsage.mockReturnValueOnce(staleUsage.promise).mockReturnValueOnce(freshUsage.promise);
    // Resolved rather than deferred: this test is about the accounts/overview/rate
    // race, and leaving the new call pending would stall the Promise.all it sits in.
    harness.api.accountTokenUsage.mockResolvedValue({ usage: {} });
    harness.api.apiKeys.mockResolvedValue({ apiKeys: [] });
    harness.api.deleteAccount.mockResolvedValue({ ok: true });

    const dashboard = useDashboard();
    harness.effects[1]!();
    const staleRefresh = harness.timers[0]!();
    expect(harness.api.accounts).toHaveBeenCalledTimes(1);

    const reload = dashboard.runAction(() => harness.api.deleteAccount("removed"));
    freshAccounts.resolve(accounts(["survivor"]));
    freshOverview.resolve({ proxy: { status: "healthy", uptimeSeconds: 2 }, requests24h: 2, successes24h: 2, averageLatencyMs: 2, accounts: { total: 1, initialized: 1 }, models: 2 });
    freshRate.resolve({ bucketSeconds: 5, bucketStarts: [2], rateWindowSeconds: 900, accounts: [] });
    freshUsage.resolve({ usage: {} });
    await reload;

    staleAccounts.resolve(accounts(["removed", "survivor"]));
    staleOverview.resolve({ proxy: { status: "healthy", uptimeSeconds: 1 }, requests24h: 1, successes24h: 1, averageLatencyMs: 1, accounts: { total: 2, initialized: 2 }, models: 1 });
    staleRate.resolve({ bucketSeconds: 5, bucketStarts: [1], rateWindowSeconds: 900, accounts: [] });
    staleUsage.resolve({ usage: {} });
    await awaitCompletion(staleRefresh, 1_000);

    expect({
      accountIds: harness.latestAccounts.map((account) => account.id),
      overviewRequests: harness.latestOverview?.requests24h,
      rateBuckets: harness.latestRate?.bucketStarts,
    }).toEqual({ accountIds: ["survivor"], overviewRequests: 2, rateBuckets: [2] });
  });

  const healthyOverview = (): Overview => ({
    proxy: { status: "healthy", uptimeSeconds: 1 },
    requests24h: 1,
    successes24h: 1,
    averageLatencyMs: 1,
    accounts: { total: 1, initialized: 1 },
    models: 1,
  });

  const mockHealthyLoad = () => {
    harness.api.overview.mockResolvedValue(healthyOverview());
    harness.api.accounts.mockResolvedValue(accounts(["a"]));
    harness.api.apiKeys.mockResolvedValue({ apiKeys: [] });
    harness.api.requestRate.mockResolvedValue({ bucketSeconds: 5, bucketStarts: [1], rateWindowSeconds: 900, accounts: [] });
    harness.api.keyUsage.mockResolvedValue({ usage: {} });
    harness.api.accountTokenUsage.mockResolvedValue({ usage: {} });
  };

  it.each([
    ["0.2.1", "0.2.2", 1],
    ["0.2.2", "0.2.2", 0],
    ["0.2.2", "0.2.1", 1],
    ["0.2.2-rc.1", "0.2.2", 1],
  ] as const)("compares document %s with first API version %s even when installation was never observed", (loaded, current, reloads) => {
    vi.mocked(document.querySelector).mockReturnValue({ content: loaded } as HTMLMetaElement);
    useDashboard();
    harness.effects[3]!();
    expect(window.location.reload).not.toHaveBeenCalled();

    // No overview succeeded before the server restarted (or before sign-in).
    harness.stateIndex = 0;
    harness.refIndex = 0;
    harness.effects = [];
    harness.stateOverrides[STATE_OVERVIEW] = {
      ...healthyOverview(),
      version: { current, latest: current, status: "latest", releaseUrl: null },
      update: { status: "idle", version: null, error: null, disabledReason: null },
    };
    useDashboard();
    harness.effects[3]!();
    expect(window.location.reload).toHaveBeenCalledTimes(reloads);
    expect(harness.api.installUpdate).not.toHaveBeenCalled();
  });

  it.each([
    ["0.2.1", "0.2.2", 1],
    ["0.2.1", "0.2.1", 0],
    ["0.2.2", "0.2.1", 1],
    [undefined, "0.2.2", 0],
  ] as const)("reloads %s → %s only when the running version changes, without observing an install", (before, current, reloads) => {
    const overview: Overview = {
      ...healthyOverview(),
      version: before ? { current: before, latest: null, status: "unavailable", releaseUrl: null } : undefined,
      update: { status: "idle", version: null, error: null, disabledReason: null },
    };
    harness.stateOverrides[STATE_OVERVIEW] = overview;
    useDashboard();
    harness.effects[3]!();
    expect(window.location.reload).not.toHaveBeenCalled();
    expect(harness.api.installUpdate).not.toHaveBeenCalled();

    // An authentication gap must not discard the version this document used.
    harness.stateIndex = 0;
    harness.refIndex = 0;
    harness.effects = [];
    harness.stateOverrides[STATE_OVERVIEW] = undefined;
    useDashboard();
    harness.effects[3]!();
    expect(window.location.reload).not.toHaveBeenCalled();

    harness.stateIndex = 0;
    harness.refIndex = 0;
    harness.effects = [];
    harness.stateOverrides[STATE_OVERVIEW] = {
      ...overview,
      version: { current, latest: current, status: "latest", releaseUrl: null },
    };
    useDashboard();
    harness.effects[3]!();
    expect(window.location.reload).toHaveBeenCalledTimes(reloads);
  });

  it("reloads after a lost install response even when the next snapshot is already idle on the new version", async () => {
    mockHealthyLoad();
    const overview: Overview = {
      ...healthyOverview(),
      version: { current: "0.2.1", latest: "0.2.2", status: "update_available", releaseUrl: null },
      update: { status: "idle", version: null, error: null, disabledReason: null },
    };
    harness.stateOverrides[STATE_OVERVIEW] = overview;
    const dashboard = useDashboard();
    harness.effects[3]!();
    harness.api.installUpdate.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    harness.api.overview.mockResolvedValue({ ...overview, version: { ...overview.version, current: "0.2.2" } });
    await dashboard.installUpdate("0.2.2");
    expect(harness.latestActionError).toBe("Failed to fetch");
    expect(harness.latestOverview?.update?.status).toBe("idle");

    harness.stateIndex = 0;
    harness.refIndex = 0;
    harness.effects = [];
    harness.stateOverrides[STATE_OVERVIEW] = harness.latestOverview;
    useDashboard();
    harness.effects[3]!();
    expect(window.location.reload).toHaveBeenCalledOnce();
  });

  it("coalesces manual update checks and reloads the result without a polling tick", async () => {
    mockHealthyLoad();
    const pending = deferred<void>();
    harness.api.checkForUpdates.mockReturnValueOnce(pending.promise);
    const dashboard = useDashboard();
    const first = dashboard.checkForUpdates();
    await dashboard.checkForUpdates();
    expect(harness.api.checkForUpdates).toHaveBeenCalledTimes(1);
    expect(harness.latestCheckingUpdates).toBe(true);
    expect(harness.api.overview).not.toHaveBeenCalled();

    const updated: Overview = {
      ...healthyOverview(),
      version: { current: "0.2.1", latest: "0.2.2", status: "update_available", releaseUrl: "https://github.com/minpeter/kiro-lb/releases/tag/v0.2.2" },
    };
    harness.api.overview.mockResolvedValue(updated);
    pending.resolve();
    await first;
    expect(harness.latestOverview?.version).toEqual(updated.version);
    expect(harness.latestCheckingUpdates).toBe(false);
  });

  it("clears the update-check spinner on failure and permits retry", async () => {
    mockHealthyLoad();
    harness.api.checkForUpdates.mockRejectedValueOnce(new DashboardApiError("check rejected", 503));
    const dashboard = useDashboard();
    await dashboard.checkForUpdates();
    expect(harness.latestActionError).toBe("check rejected");
    expect(harness.latestCheckingUpdates).toBe(false);

    harness.api.checkForUpdates.mockResolvedValueOnce({});
    await dashboard.checkForUpdates();
    expect(harness.api.checkForUpdates).toHaveBeenCalledTimes(2);
    expect(harness.latestActionError).toBeNull();
    expect(harness.latestCheckingUpdates).toBe(false);
  });

  it("sends the confirmed version exactly once and reports a rejected installation", async () => {
    mockHealthyLoad();
    const pending = deferred<void>();
    harness.api.installUpdate.mockReturnValueOnce(pending.promise);
    const dashboard = useDashboard();
    const first = dashboard.installUpdate("0.2.2");
    await dashboard.installUpdate("0.2.2");
    expect(harness.api.installUpdate).toHaveBeenCalledExactlyOnceWith("0.2.2");
    pending.reject(new DashboardApiError("The available version changed", 409));
    await first;
    expect(harness.latestActionError).toBe("The available version changed");
    harness.api.installUpdate.mockResolvedValueOnce({ status: "downloading" });
    await dashboard.installUpdate("0.2.3");
    expect(harness.api.installUpdate).toHaveBeenLastCalledWith("0.2.3");
    expect(harness.latestActionError).toBeNull();
  });

  it("keeps data and reports a connection error on a non-401 failure, then clears it on recovery", async () => {
    mockHealthyLoad();
    const dashboard = useDashboard();
    await awaitCompletion(dashboard.reload(), 1_000);
    expect(harness.latestOverview?.requests24h).toBe(1);

    harness.api.overview.mockRejectedValue(new DashboardApiError("upstream exploded", 500));
    await awaitCompletion(dashboard.reload(), 1_000);

    expect({
      overviewKept: harness.latestOverview?.requests24h,
      accountsKept: harness.latestAccounts.map((account) => account.id),
      deAuthed: harness.latestAuth,
      connectionError: harness.latestConnectionError,
    }).toEqual({ overviewKept: 1, accountsKept: ["a"], deAuthed: true, connectionError: "upstream exploded" });

    harness.api.overview.mockResolvedValue(healthyOverview());
    await awaitCompletion(dashboard.reload(), 1_000);
    expect(harness.latestConnectionError).toBeNull();
  });

  it("de-authenticates and clears data only on a 401 failure", async () => {
    mockHealthyLoad();
    const dashboard = useDashboard();
    await awaitCompletion(dashboard.reload(), 1_000);

    harness.api.overview.mockRejectedValue(new DashboardApiError("Dashboard authentication required", 401));
    await awaitCompletion(dashboard.reload(), 1_000);

    expect({ deAuthed: harness.latestAuth, overviewCleared: harness.latestOverview }).toEqual({
      deAuthed: false,
      overviewCleared: undefined,
    });
  });

  it("suppresses non-exact 401 session probe messages silently as signed-out state", async () => {
    mockHealthyLoad();
    const dashboard = useDashboard();
    harness.api.overview.mockRejectedValue(new DashboardApiError("Request failed", 401));
    await awaitCompletion(dashboard.reload(), 1_000);

    expect({
      deAuthed: harness.latestAuth,
      error: harness.latestError,
      connectionError: harness.latestConnectionError,
    }).toEqual({
      deAuthed: false,
      error: "",
      connectionError: null,
    });
  });

  it("surfaces a failed action instead of throwing, and still resyncs", async () => {
    mockHealthyLoad();
    harness.api.deleteAccount.mockRejectedValue(new DashboardApiError("delete rejected", 500));
    const dashboard = useDashboard();
    await awaitCompletion(dashboard.reload(), 1_000);
    const overviewCallsBefore = harness.api.overview.mock.calls.length;

    await awaitCompletion(dashboard.runAction(() => harness.api.deleteAccount("a")), 1_000);

    expect({
      actionError: harness.latestActionError,
      resynced: harness.api.overview.mock.calls.length > overviewCallsBefore,
    }).toEqual({ actionError: "delete rejected", resynced: true });
  });

  it("a quiet live tick cannot strand the table on its loading skeleton", async () => {
    mockHealthyLoad();
    const dashboard = useDashboard();
    await awaitCompletion(dashboard.reload(), 1_000);

    // Operator changes the log page: the non-quiet load starts and its response
    // is slow.
    const slowPage = deferred<RequestLogPage>();
    harness.api.requestLogs.mockReturnValueOnce(slowPage.promise);
    const pageLoad = dashboard.reload();
    // Let the microtask chain reach loadLogs before asserting the flag.
    await new Promise((resolve) => realSetTimeout(resolve, 0));
    expect(harness.latestLogsLoading).toBe(true);

    // The 1-second live tick fires while the page load is in flight; its quiet
    // log fetch resolves immediately.
    harness.api.requestLogs.mockResolvedValueOnce(logs);
    harness.effects[1]!();
    await awaitCompletion(harness.timers.at(-1)!(), 1_000);

    // The operator's page load resolves; its response was superseded by the tick.
    slowPage.resolve({ logs: [], total: 1, limit: 25, offset: 25, hasMore: false });
    await awaitCompletion(pageLoad, 1_000);

    expect(harness.latestLogsLoading).toBe(false);
  });

  it("backs off the live poll while failing and resets the cadence on recovery", async () => {
    mockHealthyLoad();
    const dashboard = useDashboard();
    await awaitCompletion(dashboard.reload(), 1_000);

    harness.effects[1]!();
    expect(harness.timerDelays.at(-1)).toBe(1_000);

    harness.api.overview.mockRejectedValue(new DashboardApiError("blip", 502));
    await awaitCompletion(harness.timers.at(-1)!(), 1_000);
    expect(harness.timerDelays.at(-1)).toBe(2_000);

    await awaitCompletion(harness.timers.at(-1)!(), 1_000);
    expect(harness.timerDelays.at(-1)).toBe(4_000);

    harness.api.overview.mockResolvedValue(healthyOverview());
    await awaitCompletion(harness.timers.at(-1)!(), 1_000);
    expect(harness.timerDelays.at(-1)).toBe(1_000);
  });

  it("clears initial isLoading even if a live poll supersedes reload during loadLogs", async () => {
    mockHealthyLoad();
    const slowInitialLogs = deferred<RequestLogPage>();
    const liveLogs = deferred<RequestLogPage>();
    harness.api.requestLogs
      .mockReturnValueOnce(slowInitialLogs.promise)
      .mockReturnValueOnce(liveLogs.promise);

    const dashboard = useDashboard();
    const initialReload = dashboard.reload();
    await new Promise((resolve) => realSetTimeout(resolve, 0));

    // A live poll fires before the initial reload's loadLogs resolves,
    // advancing dashboardRequestId past the initial reload's id.
    harness.effects[1]!();
    const liveTick = harness.timers.at(-1)!();
    await new Promise((resolve) => realSetTimeout(resolve, 0));

    slowInitialLogs.resolve(logs);
    await awaitCompletion(initialReload, 1_000);
    expect(harness.latestLoading).toBe(false);

    liveLogs.resolve(logs);
    await awaitCompletion(liveTick, 1_000);
    expect(harness.latestLoading).toBe(false);
  });

  it("prevents a quiet live poll from overwriting logs with a stale page after offset changes", async () => {
    mockHealthyLoad();
    const liveOverview = deferred<Overview>();
    const staleQuietLogs = deferred<RequestLogPage>();
    const page2Logs: RequestLogPage = {
      logs: [{ id: 2, created_at: 2, route: "/v1/messages", status_code: 200, latency_ms: 10 }],
      total: 50,
      limit: 25,
      offset: 25,
      hasMore: false,
    };
    const page1Logs: RequestLogPage = {
      logs: [{ id: 1, created_at: 1, route: "/v1/messages", status_code: 200, latency_ms: 10 }],
      total: 50,
      limit: 25,
      offset: 0,
      hasMore: true,
    };

    const dashboard = useDashboard();
    await awaitCompletion(dashboard.reload(), 1_000);

    // Live poll starts while on offset=0, suspended in Promise.all.
    harness.api.overview.mockReturnValueOnce(liveOverview.promise);
    harness.effects[1]!();
    const liveTick = harness.timers.at(-1)!();

    // Operator moves to offset=25 before live poll finishes its batch.
    dashboard.setLogOffset(25);
    harness.api.requestLogs.mockResolvedValueOnce(page2Logs);
    harness.stateOverrides[10] = 25; // offset state
    harness.stateIndex = 0;
    harness.refIndex = 0;
    harness.effects = [];
    useDashboard();
    harness.effects[2]!();
    await new Promise((resolve) => realSetTimeout(resolve, 0));
    expect(harness.latestLogs?.offset).toBe(25);

    // Now the live poll finishes its batch and fetches logs; it must query offset=25
    // rather than the stale offset=0 closure.
    harness.api.requestLogs.mockReturnValueOnce(staleQuietLogs.promise);
    liveOverview.resolve(healthyOverview());
    await new Promise((resolve) => realSetTimeout(resolve, 0));
    expect(harness.api.requestLogs).toHaveBeenLastCalledWith(25, 25, "", "newest");

    // Even if another offset change happens before that quiet fetch resolves,
    // its stale response is discarded.
    dashboard.setLogOffset(0);
    staleQuietLogs.resolve(page1Logs);
    await awaitCompletion(liveTick, 1_000);
    expect(harness.latestLogs?.offset).toBe(25);
  });

  it("ignores stale A-B-A setRateWindow responses and responses arriving after 401", async () => {
    mockHealthyLoad();
    const req1 = deferred<RequestRate>();
    const req2 = deferred<RequestRate>();
    const req3 = deferred<RequestRate>();
    const rateOld: RequestRate = { bucketSeconds: 20, bucketStarts: [10], rateWindowSeconds: 3600, accounts: [] };
    const rateMid: RequestRate = { bucketSeconds: 5, bucketStarts: [20], rateWindowSeconds: 900, accounts: [] };
    const rateNew: RequestRate = { bucketSeconds: 20, bucketStarts: [30], rateWindowSeconds: 3600, accounts: [] };

    const dashboard = useDashboard();
    harness.api.requestRate
      .mockReturnValueOnce(req1.promise)
      .mockReturnValueOnce(req2.promise)
      .mockReturnValueOnce(req3.promise);

    dashboard.setRateWindow(3600);
    dashboard.setRateWindow(900);
    dashboard.setRateWindow(3600);

    req2.resolve(rateMid);
    req3.resolve(rateNew);
    await new Promise((resolve) => realSetTimeout(resolve, 0));
    expect(harness.latestRate).toEqual(rateNew);

    // Older request for the same 3600s window must not overwrite the newer one.
    req1.resolve(rateOld);
    await new Promise((resolve) => realSetTimeout(resolve, 0));
    expect(harness.latestRate).toEqual(rateNew);

    // Now start another rate window fetch, then hit 401 before it resolves.
    const afterAuthReq = deferred<RequestRate>();
    harness.api.requestRate.mockReturnValueOnce(afterAuthReq.promise);
    dashboard.setRateWindow(900);

    harness.api.overview.mockRejectedValueOnce(new DashboardApiError("Dashboard authentication required", 401));
    await awaitCompletion(dashboard.reload(), 1_000);
    expect(harness.latestAuth).toBe(false);
    expect(harness.latestRate).toBeUndefined();

    afterAuthReq.resolve(rateMid);
    await new Promise((resolve) => realSetTimeout(resolve, 0));
    expect(harness.latestRate).toBeUndefined();
  });

  it("keeps isMutating true until all overlapping runAction calls finish", async () => {
    mockHealthyLoad();
    const action1 = deferred<void>();
    const action2 = deferred<void>();
    const dashboard = useDashboard();

    const first = dashboard.runAction(() => action1.promise);
    const second = dashboard.runAction(() => action2.promise);
    expect(harness.latestMutating).toBe(true);

    action1.resolve();
    await awaitCompletion(first, 1_000);
    expect(harness.latestMutating).toBe(true);

    action2.resolve();
    await awaitCompletion(second, 1_000);
    expect(harness.latestMutating).toBe(false);
  });
});
