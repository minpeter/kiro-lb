import { useCallback, useEffect } from "react";
import { parseAsString, parseAsStringLiteral, useQueryState } from "nuqs";
import { TAB_IDS, type RequestLogOrder, type TabId } from "./types";
import { RATE_WINDOWS, type RateWindowSeconds } from "./use-dashboard";

const isTabId = (value: string): value is TabId => (TAB_IDS as readonly string[]).includes(value);

const readLegacyHash = (): TabId | null => {
  const candidate = window.location.hash.replace(/^#/, "");
  if (!candidate) return null;
  if (candidate === "theme") return "settings";
  return isTabId(candidate) ? candidate : null;
};

const tabParser = parseAsStringLiteral(TAB_IDS).withDefault("overview").withOptions({
  clearOnDefault: true,
  history: "push",
});

/**
 * Keeps the active tab in URL query params via nuqs (`?tab=...`, omitting default `overview`)
 * while preserving legacy `#hash` links (`#accounts`, `#theme` -> `settings`).
 */
export function useTabHash(): [TabId, (value: string) => void] {
  const [tab, setTab] = useQueryState("tab", tabParser);

  useEffect(() => {
    const syncFromHash = () => {
      const hashTab = readLegacyHash();
      if (!hashTab) return;
      const params = new URLSearchParams(window.location.search);
      if (!params.has("tab")) {
        void setTab(hashTab, { history: "replace" });
      }
    };
    syncFromHash();
    window.addEventListener("hashchange", syncFromHash);
    return () => window.removeEventListener("hashchange", syncFromHash);
  }, [setTab]);

  const selectTab = useCallback(
    (value: string) => {
      const next = isTabId(value) ? value : "overview";
      void setTab(next);
      if (window.location.hash) {
        const nextUrl = `${window.location.pathname}${window.location.search}`;
        window.history.replaceState(window.history.state, "", nextUrl);
      }
    },
    [setTab],
  );

  return [tab, selectTab];
}

const RATE_WINDOW_LABELS = ["15m", "1h", "6h"] as const;
type RateWindowLabel = (typeof RATE_WINDOW_LABELS)[number];
const LOG_ORDERS = ["newest", "oldest"] as const satisfies readonly RequestLogOrder[];

const rateWindowParser = parseAsStringLiteral(RATE_WINDOW_LABELS).withDefault("15m").withOptions({
  clearOnDefault: true,
  history: "replace",
});
const logModelParser = parseAsString.withDefault("").withOptions({
  clearOnDefault: true,
  history: "replace",
});
const logOrderParser = parseAsStringLiteral(LOG_ORDERS).withDefault("newest").withOptions({
  clearOnDefault: true,
  history: "replace",
});

const labelToSeconds = (label: RateWindowLabel): RateWindowSeconds =>
  RATE_WINDOWS.find((w) => w.label === label)?.seconds ?? 900;

const secondsToLabel = (seconds: RateWindowSeconds): RateWindowLabel =>
  RATE_WINDOWS.find((w) => w.seconds === seconds)?.label ?? "15m";

/** Persists dashboard rate-window and request-log filter controls in URL query params (omitting defaults). */
export function useDashboardUrlFilters() {
  const [windowLabel, setWindowLabel] = useQueryState("window", rateWindowParser);
  const [logModel, setLogModelQuery] = useQueryState("model", logModelParser);
  const [logOrder, setLogOrderQuery] = useQueryState("order", logOrderParser);

  const rateWindow = labelToSeconds(windowLabel);

  const setRateWindowQuery = useCallback(
    (seconds: RateWindowSeconds) => {
      void setWindowLabel(secondsToLabel(seconds));
    },
    [setWindowLabel],
  );

  const setModelQuery = useCallback(
    (model: string) => {
      void setLogModelQuery(model);
    },
    [setLogModelQuery],
  );

  const setOrderQuery = useCallback(
    (order: RequestLogOrder) => {
      void setLogOrderQuery(order);
    },
    [setLogOrderQuery],
  );

  return {
    rateWindow,
    logModel,
    logOrder,
    setRateWindowQuery,
    setModelQuery,
    setOrderQuery,
  };
}
