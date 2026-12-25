import { useCallback, useEffect, useRef, useState } from "react";
import { AUTH_REQUIRED, DashboardApiError, dashboardApi } from "./api";
import type {
  Account,
  AccountTokenUsage,
  ApiKey,
  KeyUsage,
  Overview,
  RequestLogOrder,
  RequestLogPage,
  RequestRate,
} from "./types";

const DEFAULT_PAGE_SIZE = 25;
const EMPTY_LOGS: RequestLogPage = { logs: [], total: 0, limit: DEFAULT_PAGE_SIZE, offset: 0, hasMore: false };
export const RATE_WINDOWS = [
  { seconds: 900, bucket: 5, label: "15m" },
  { seconds: 3600, bucket: 20, label: "1h" },
  { seconds: 21600, bucket: 120, label: "6h" },
] as const;
export type RateWindowSeconds = (typeof RATE_WINDOWS)[number]["seconds"];

const rateBucket = (seconds: RateWindowSeconds) => RATE_WINDOWS.find((w) => w.seconds === seconds)?.bucket ?? 5;
/** Live refresh cadence. Each poll costs ~2ms of server work, all of it local. */
export const REFRESH_INTERVAL_MS = 1000;
/** Ceiling for the failure backoff so a long outage still recovers within seconds. */
export const MAX_REFRESH_INTERVAL_MS = 10_000;

export type DashboardState = {
  overview?: Overview;
  accounts: Account[];
  apiKeys: ApiKey[];
  keyUsage: KeyUsage;
  accountTokenUsage: AccountTokenUsage;
  logs: RequestLogPage;
  rate?: RequestRate;
  rateWindow: RateWindowSeconds;
  setRateWindow: (seconds: RateWindowSeconds) => void;
  /** True only for the initial load, so refreshes do not flash skeletons. */
  isLoading: boolean;
  isLogsLoading: boolean;
  isAuthenticated: boolean;
  isMutating: boolean;
  isLive: boolean;
  lastUpdatedAt?: number;
  error: string;
  /** Non-auth fetch failure while data is kept on screen; null when healthy. */
  connectionError: string | null;
  /** Last failed mutation (revoke/delete/refresh); dismissed via clearActionError. */
  actionError: string | null;
  clearActionError: () => void;
  actionNotice: string | null;
  notify: (message: string) => void;
  clearActionNotice: () => void;
  refreshUsageQuietly: () => Promise<void>;
  isCheckingUpdates: boolean;
  checkForUpdates: () => Promise<void>;
  isInstallingUpdate: boolean;
  installUpdate: (version: string) => Promise<void>;
  reload: () => Promise<void>;
  setIsLive: (live: boolean) => void;
  runAction: (action: () => Promise<unknown>) => Promise<void>;
  signIn: (password: string) => Promise<void>;
  signOut: () => Promise<void>;
  setLogLimit: (limit: number) => void;
  setLogOffset: (offset: number) => void;
  logModel: string;
  logOrder: RequestLogOrder;
  setLogModel: (model: string) => void;
  setLogOrder: (order: RequestLogOrder) => void;
};

export type DashboardInitialQuery = {
  rateWindow?: RateWindowSeconds;
  logModel?: string;
  logOrder?: RequestLogOrder;
};

export function useDashboard(initial: DashboardInitialQuery = {}): DashboardState {
  const initialRateWindow = initial.rateWindow ?? 900;
  const initialLogModel = initial.logModel ?? "";
  const initialLogOrder = initial.logOrder ?? "newest";
  const [overview, setOverview] = useState<Overview>();
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [apiKeys, setApiKeys] = useState<ApiKey[]>([]);
  const [keyUsage, setKeyUsage] = useState<KeyUsage>({});
  const [accountTokenUsage, setAccountTokenUsage] = useState<AccountTokenUsage>({});
  const [logs, setLogs] = useState<RequestLogPage>(EMPTY_LOGS);
  const [rate, setRate] = useState<RequestRate>();
  const [isLive, setIsLive] = useState(true);
  const [lastUpdatedAt, setLastUpdatedAt] = useState<number>();
  const [limit, setLimit] = useState(DEFAULT_PAGE_SIZE);
  const [offset, setOffset] = useState(0);
  const [isLoading, setIsLoading] = useState(true);
  const [isLogsLoading, setIsLogsLoading] = useState(false);
  const [isAuthenticated, setIsAuthenticated] = useState(false);
  const [isMutating, setIsMutating] = useState(false);
  const [error, setError] = useState("");
  // Appended after the states above on purpose: use-dashboard.test.ts addresses
  // useState calls by index, so new state must never shift existing indices.
  const [connectionError, setConnectionError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [logModel, setLogModel] = useState(initialLogModel);
  const [logOrder, setLogOrder] = useState<RequestLogOrder>(initialLogOrder);
  const [actionNotice, setActionNotice] = useState<string | null>(null);
  const [isCheckingUpdates, setIsCheckingUpdates] = useState(false);
  const [isRequestingInstall, setIsRequestingInstall] = useState(false);
  const [rateWindow, setRateWindowState] = useState<RateWindowSeconds>(initialRateWindow);
  const rateWindowRef = useRef<RateWindowSeconds>(initialRateWindow);
  const installingRef = useRef(false);
  const checkingUpdatesRef = useRef(false);
  // The server stamps the document before any API request can observe a restart.
  // Vite development pages have no stamp and fall back to the first API version.
  const loadedVersionRef = useRef(document.querySelector<HTMLMetaElement>('meta[name="kirolb-version"]')?.content);
  const currentVersion = overview?.version?.current;
  const isInstallingUpdate = isRequestingInstall || overview?.update?.status === "downloading" || overview?.update?.status === "restarting";
  // Pagination reads must not resurrect a stale page after a newer request.
  const logRequestId = useRef(0);
  // Reloads and live polls share this generation so stale responses cannot overwrite current dashboard state.
  const dashboardRequestId = useRef(0);
  // Live-poll cadence with failure backoff; a ref so a failed tick can slow the
  // next arm without re-running the polling effect.
  const pollDelayRef = useRef(REFRESH_INTERVAL_MS);
  // Monotonic generation for rate-window fetches so ABA switches and post-401
  // responses cannot overwrite newer or cleared rate data.
  const rateRequestId = useRef(0);
  // Latest log query params so a quiet live poll or slow reload never fetches or
  // writes a page for a superseded filter/offset closure.
  const logQueryRef = useRef({
    limit: DEFAULT_PAGE_SIZE,
    offset: 0,
    model: initialLogModel,
    order: initialLogOrder,
  });
  logQueryRef.current = { limit, offset, model: logModel, order: logOrder };
  // In-flight counter for runAction so overlapping mutations cannot prematurely
  // clear isMutating while another mutation is still running.
  const activeMutationsRef = useRef(0);

  const handleFailure = useCallback((cause: unknown) => {
    const message = (cause as Error).message;
    const isAuthFailure = (cause instanceof DashboardApiError && cause.status === 401) || message === AUTH_REQUIRED;
    if (!isAuthFailure) {
      // A blip, restart, or upstream 5xx: keep the last-known data on screen
      // and slow the poll instead of dumping the operator at the login card.
      setConnectionError(message || "Request failed");
      pollDelayRef.current = Math.min(pollDelayRef.current * 2, MAX_REFRESH_INTERVAL_MS);
      return;
    }
    setIsAuthenticated(false);
    // Invalidate any in-flight rate-window fetch so it cannot repopulate
    // authenticated rate data after de-authentication.
    rateRequestId.current += 1;
    setOverview(undefined);
    setAccounts([]);
    setApiKeys([]);
    setLogs(EMPTY_LOGS);
    setRate(undefined);
    setKeyUsage({});
    setAccountTokenUsage({});
    setConnectionError(null);
    // A missing or expired session is the expected signed-out state, not an error.
    setError("");
  }, []);

  const noteSuccess = useCallback(() => {
    setIsAuthenticated(true);
    setIsLoading(false);
    setLastUpdatedAt(Date.now());
    setConnectionError(null);
    pollDelayRef.current = REFRESH_INTERVAL_MS;
  }, []);

  // ``quiet`` skips the loading flag: a background poll must not swap the table
  // for skeletons every few seconds, which reads as flashing. Only non-quiet
  // calls advance the generation counter: a quiet tick superseding an
  // operator-initiated load discarded its response while the `finally` below
  // cleared the flag only for the latest id, leaving the table on skeletons
  // forever. Concurrent quiet calls share a generation; the newest one wins
  // because it awaits later.
  const loadLogs = useCallback(
    async (
      nextLimit: number,
      nextOffset: number,
      quiet = false,
      queryModel = logModel,
      queryOrder = logOrder,
    ) => {
      const requestId = quiet ? logRequestId.current : ++logRequestId.current;
      if (!quiet) setIsLogsLoading(true);
      try {
        const page = await dashboardApi.requestLogs(nextLimit, nextOffset, queryModel, queryOrder);
        const currentQuery = logQueryRef.current;
        const queryStillMatches =
          currentQuery.limit === nextLimit &&
          currentQuery.offset === nextOffset &&
          currentQuery.model === queryModel &&
          currentQuery.order === queryOrder;
        if (requestId !== logRequestId.current || !queryStillMatches) return;
        // Deleted or expired rows can leave the offset past the end of the table.
        if (page.logs.length === 0 && page.total > 0 && nextOffset > 0) {
          logQueryRef.current = { ...logQueryRef.current, offset: 0 };
          setOffset(0);
          return;
        }
        setLogs(page);
      } finally {
        if (!quiet && requestId === logRequestId.current) setIsLogsLoading(false);
      }
    },
    [logModel, logOrder],
  );

  const reload = useCallback(async () => {
    const requestId = ++dashboardRequestId.current;
    try {
      const window = rateWindowRef.current;
      const rateReqId = rateRequestId.current;
      const [nextOverview, nextAccounts, nextKeys, nextRate, nextKeyUsage, nextAccountUsage] = await Promise.all([
        dashboardApi.overview(),
        dashboardApi.accounts(),
        dashboardApi.apiKeys(),
        dashboardApi.requestRate(window, rateBucket(window)),
        dashboardApi.keyUsage(),
        dashboardApi.accountTokenUsage(),
      ]);
      if (requestId !== dashboardRequestId.current) return;
      setOverview(nextOverview);
      setAccounts(nextAccounts.accounts);
      setApiKeys(nextKeys.apiKeys);
      if (window === rateWindowRef.current && rateReqId === rateRequestId.current) setRate(nextRate);
      setKeyUsage(nextKeyUsage.usage);
      setAccountTokenUsage(nextAccountUsage.usage);
      noteSuccess();
      setError("");
      const currentQuery = logQueryRef.current;
      await loadLogs(currentQuery.limit, currentQuery.offset, false, currentQuery.model, currentQuery.order);
    } catch (cause) {
      if (requestId === dashboardRequestId.current) handleFailure(cause);
    } finally {
      if (requestId === dashboardRequestId.current) setIsLoading(false);
    }
  }, [handleFailure, loadLogs, noteSuccess]);

  // Live tick. Only the time-varying panels are refetched: API keys do not
  // change on their own, and refetching the log page every second would fight
  // the operator's pagination.
  const refreshLive = useCallback(async () => {
    const requestId = ++dashboardRequestId.current;
    try {
      const window = rateWindowRef.current;
      const rateReqId = rateRequestId.current;
      const [nextOverview, nextAccounts, nextRate, nextKeyUsage, nextAccountUsage] = await Promise.all([
        dashboardApi.overview(),
        dashboardApi.accounts(),
        dashboardApi.requestRate(window, rateBucket(window)),
        dashboardApi.keyUsage(),
        dashboardApi.accountTokenUsage(),
      ]);
      if (requestId !== dashboardRequestId.current) return;
      setOverview(nextOverview);
      setAccounts(nextAccounts.accounts);
      if (window === rateWindowRef.current && rateReqId === rateRequestId.current) setRate(nextRate);
      setKeyUsage(nextKeyUsage.usage);
      setAccountTokenUsage(nextAccountUsage.usage);
      noteSuccess();
      // The log has its own paging and generation guard, so it is refreshed
      // through loadLogs rather than folded into the batch above. Read the
      // latest query ref so a filter/page change during Promise.all is never
      // overwritten by a stale closure.
      const currentQuery = logQueryRef.current;
      await loadLogs(currentQuery.limit, currentQuery.offset, true, currentQuery.model, currentQuery.order);
    } catch (cause) {
      if (requestId === dashboardRequestId.current) handleFailure(cause);
    } finally {
      if (requestId === dashboardRequestId.current) setIsLoading(false);
    }
  }, [handleFailure, loadLogs, noteSuccess]);

  const setRateWindow = useCallback((seconds: RateWindowSeconds) => {
    rateWindowRef.current = seconds;
    setRateWindowState(seconds);
    const reqId = ++rateRequestId.current;
    void dashboardApi
      .requestRate(seconds, rateBucket(seconds))
      .then((next) => {
        if (rateRequestId.current === reqId && rateWindowRef.current === seconds) setRate(next);
      })
      .catch((cause) => {
        if (rateRequestId.current === reqId && rateWindowRef.current === seconds) handleFailure(cause);
      });
  }, [handleFailure]);

  useEffect(() => {
    void reload();
    // Refetch only the log window when pagination changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Live polling. A hidden tab stops fetching and resumes on focus, so a
  // dashboard left open overnight does not keep hitting the API. Overlapping
  // ticks are impossible because the next timer is armed after the fetch settles.
  useEffect(() => {
    if ((!isLive && !isInstallingUpdate) || !isAuthenticated) return;

    let stopped = false;
    let timer: number | undefined;

    const tick = async () => {
      if (document.visibilityState === "visible") await refreshLive();
      if (!stopped) timer = window.setTimeout(tick, pollDelayRef.current);
    };

    timer = window.setTimeout(tick, pollDelayRef.current);
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [isAuthenticated, isLive, isInstallingUpdate, refreshLive]);

  useEffect(() => {
    if (!isAuthenticated) return;
    void loadLogs(limit, offset).catch(handleFailure);
  }, [handleFailure, isAuthenticated, limit, loadLogs, offset]);

  useEffect(() => {
    if (!currentVersion) return;
    // A hidden tab or a lost install response can miss the entire installation.
    // Reload on a running-version change, even if the server is already idle.
    if (loadedVersionRef.current && loadedVersionRef.current !== currentVersion) {
      window.location.reload();
    } else {
      loadedVersionRef.current = currentVersion;
    }
  }, [currentVersion]);

  // Used by the periodic quota refresh. runAction would flip isMutating and call
  // reload(), which repaints every panel through its loading state.
  const refreshUsageQuietly = useCallback(async () => {
    try {
      await dashboardApi.refreshUsage();
      await refreshLive();
    } catch {
      // A background refresh that fails is retried on the next tick; surfacing
      // it would put an error banner on screen the user did not ask for.
    }
  }, [refreshLive]);

  const runAction = useCallback(
    async (action: () => Promise<unknown>) => {
      activeMutationsRef.current += 1;
      setIsMutating(true);
      try {
        await action();
        setActionError(null);
      } catch (cause) {
        // A failed mutation must be visible; swallowing it here is what made
        // Revoke/Delete look successful while doing nothing.
        setActionError((cause as Error).message || "Action failed");
      } finally {
        // Resync regardless: a partial mutation is worse when the screen keeps
        // showing the pre-action state.
        try {
          await reload();
        } finally {
          activeMutationsRef.current = Math.max(0, activeMutationsRef.current - 1);
          if (activeMutationsRef.current === 0) setIsMutating(false);
        }
      }
    },
    [reload],
  );

  const checkForUpdates = useCallback(async () => {
    if (checkingUpdatesRef.current) return;
    checkingUpdatesRef.current = true;
    setIsCheckingUpdates(true);
    try {
      // runAction reloads even when live updates are paused and reports errors.
      await runAction(() => dashboardApi.checkForUpdates());
    } finally {
      checkingUpdatesRef.current = false;
      setIsCheckingUpdates(false);
    }
  }, [runAction]);

  const installUpdate = useCallback(async (version: string) => {
    if (installingRef.current || isInstallingUpdate) return;
    installingRef.current = true;
    setIsRequestingInstall(true);
    try {
      await runAction(async () => {
        const update = await dashboardApi.installUpdate(version);
        // Keep polling through a lost reload response, even while live is
        // paused. A restored old process reports idle and clears the busy UI.
        setOverview((current) => current ? { ...current, update } : current);
      });
    } finally {
      installingRef.current = false;
      setIsRequestingInstall(false);
    }
  }, [isInstallingUpdate, runAction]);

  const signIn = useCallback(
    async (password: string) => {
      setError("");
      try {
        await dashboardApi.login(password);
        setError("");
        await reload();
      } catch (cause) {
        setError((cause as Error).message);
      }
    },
    [reload],
  );

  const signOut = useCallback(async () => {
    rateRequestId.current += 1;
    try {
      await dashboardApi.logout();
    } catch (cause) {
      handleFailure(cause);
    } finally {
      await reload();
    }
  }, [handleFailure, reload]);

  const setLogLimit = useCallback((next: number) => {
    logQueryRef.current = { ...logQueryRef.current, limit: next, offset: 0 };
    setLimit(next);
    setOffset(0);
  }, []);

  const setLogOffset = useCallback((next: number) => {
    logQueryRef.current = { ...logQueryRef.current, offset: next };
    setOffset(next);
  }, []);

  const clearActionError = useCallback(() => setActionError(null), []);

  return {
    overview,
    accounts,
    apiKeys,
    keyUsage,
    accountTokenUsage,
    logs,
    rate,
    rateWindow,
    setRateWindow,
    isLoading,
    isLogsLoading,
    isAuthenticated,
    isMutating,
    isLive,
    lastUpdatedAt,
    error,
    connectionError,
    actionError,
    clearActionError,
    reload,
    setIsLive,
    runAction,
    signIn,
    signOut,
    setLogLimit,
    setLogOffset,
    actionNotice,
    notify: setActionNotice,
    clearActionNotice: () => setActionNotice(null),
    refreshUsageQuietly,
    isCheckingUpdates,
    checkForUpdates,
    isInstallingUpdate,
    installUpdate,
    logModel,
    logOrder,
    // Filtering or reordering changes which rows page 1 holds, so the offset
    // resets; keeping it would land the user on an empty page.
    setLogModel: (model: string) => {
      logQueryRef.current = { ...logQueryRef.current, model, offset: 0 };
      setLogModel(model);
      setOffset(0);
    },
    setLogOrder: (order: RequestLogOrder) => {
      logQueryRef.current = { ...logQueryRef.current, order, offset: 0 };
      setLogOrder(order);
      setOffset(0);
    },
  };
}
