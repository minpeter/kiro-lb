import { Children, isValidElement, type ReactElement, type ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type {
  DataOverview,
  DashboardModels,
  EndpointsResponse,
  GatewayTunables,
  ModelCostsResponse,
  PromptFilterSettings,
  ProxyChain,
} from "./types";

type Effect = () => void | (() => void);
type Props = {
  id?: string;
  children?: ReactNode;
  disabled?: boolean;
  value?: string | number;
  onClick?: () => void;
  onChange?: (event: { target: { value: string } }) => void;
};

const harness = vi.hoisted(() => ({
  states: [] as unknown[],
  stateIndex: 0,
  refs: [] as { current: unknown }[],
  refIndex: 0,
  effects: [] as Effect[],
  api: {
    endpoints: vi.fn<() => Promise<EndpointsResponse>>(),
    saveEndpoints: vi.fn<(patch: Record<string, unknown>) => Promise<{ settings: EndpointsResponse["settings"] }>>(),
    promptFilter: vi.fn<() => Promise<PromptFilterSettings>>(),
    tunables: vi.fn<() => Promise<GatewayTunables>>(),
    dataOverview: vi.fn<() => Promise<DataOverview>>(),
    modelCosts: vi.fn<() => Promise<ModelCostsResponse>>(),
    proxies: vi.fn<() => Promise<ProxyChain>>(),
    dashboardModels: vi.fn<() => Promise<DashboardModels>>(),
  },
  pushError: vi.fn(),
  onNotice: vi.fn(),
}));

vi.mock("react", async (importOriginal) => ({
  ...await importOriginal<typeof import("react")>(),
  useState: (initial: unknown) => {
    const index = harness.stateIndex++;
    if (!(index in harness.states)) harness.states[index] = typeof initial === "function" ? initial() : initial;
    return [harness.states[index], (value: unknown) => {
      harness.states[index] = typeof value === "function" ? value(harness.states[index]) : value;
    }];
  },
  useRef: (initial: unknown) => (harness.refs[harness.refIndex++] ??= { current: initial }),
  useCallback: <T,>(callback: T) => callback,
  useEffect: (effect: Effect) => {
    harness.effects.push(effect);
  },
}));

vi.mock("./api", () => ({ dashboardApi: harness.api }));
vi.mock("./alerts", () => ({ pushError: harness.pushError }));
vi.mock("./components/model-listing-card", () => ({ ModelListingCard: () => null }));
vi.mock("./preferences", async (importOriginal) => {
  const original = await importOriginal<typeof import("./preferences")>();
  return {
    ...original,
    usePreferences: () => ({
      language: "en-US",
      t: (key: Parameters<typeof original.translate>[1], vars?: Record<string, string | number>) =>
        original.translate("en-US", key, vars),
    }),
  };
});

import { SettingsPanel } from "./components/settings-panel";

function render() {
  harness.stateIndex = 0;
  harness.refIndex = 0;
  harness.effects = [];
  return SettingsPanel({ onNotice: harness.onNotice });
}

function findAll(node: ReactNode, predicate: (props: Props) => boolean, out: ReactElement<Props>[] = []): ReactElement<Props>[] {
  for (const child of Children.toArray(node)) {
    if (!isValidElement<Props>(child)) continue;
    if (predicate(child.props)) out.push(child);
    findAll(child.props.children, predicate, out);
  }
  return out;
}

const baseEndpoints = (): EndpointsResponse => ({
  available: [{ key: "kiro", name: "Kiro", host: "kiro.example" }],
  region: "us-east-1",
  pingRepsDefault: 1,
  pingRepsRange: [1, 5],
  probeIntervalRange: [5, 1440],
  settings: {
    rotation: false,
    order: ["kiro"],
    cooldownSeconds: 30,
    strategy: "fastest",
    probeModel: "",
    probeIntervalMinutes: 0,
  },
});

const baseTunables = (): GatewayTunables => ({
  tokenRefreshSeconds: 960,
  tokenRefreshRange: [60, 3600],
  loadBalancing: "session",
  loadBalancingStrategies: ["session", "weighted"],
  maxConcurrency: 0,
  maxAccountConcurrency: 0,
  queueTimeoutSeconds: 30,
  queueTimeoutRange: [5, 300],
});

const baseDataOverview = (): DataOverview => ({
  requestLogs: 0,
  keyModelUsage: 0,
  dbSizeBytes: 0,
  dbPath: "data/dashboard.sqlite3",
});

beforeEach(() => {
  vi.clearAllMocks();
  harness.states = [];
  harness.refs = [];
  harness.api.endpoints.mockResolvedValue(baseEndpoints());
  harness.api.promptFilter.mockResolvedValue({ shortenTools: true, writeHint: true });
  harness.api.tunables.mockResolvedValue(baseTunables());
  harness.api.dataOverview.mockResolvedValue(baseDataOverview());
  harness.api.modelCosts.mockResolvedValue({ models: [] });
  harness.api.proxies.mockResolvedValue({ proxies: [], fromEnv: false });
  harness.api.dashboardModels.mockResolvedValue({ models: [], hidden: [] });
});

describe("SettingsPanel", () => {
  it("syncs clamped probeInterval after save so the form is immediately clean", async () => {
    harness.api.saveEndpoints.mockResolvedValueOnce({
      settings: {
        rotation: false,
        order: ["kiro"],
        cooldownSeconds: 30,
        strategy: "fastest",
        probeModel: "",
        probeIntervalMinutes: 5,
      },
    });

    render();
    harness.effects[0]!();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    const loaded = render();
    const probeInput = findAll(loaded, (props) => props.id === "probe-interval")[0]!;
    expect(probeInput.props.value).toBe(0);

    // Operator types 2 (below the 5-minute floor) and clicks Save directly without blurring.
    probeInput.props.onChange!({ target: { value: "2" } });

    const dirtyTree = render();
    const saveButton = findAll(dirtyTree, (props) => props.children === "Save" && Boolean(props.onClick))[0]!;
    expect(saveButton.props.disabled).toBe(false);

    saveButton.props.onClick!();
    await Promise.resolve();
    await Promise.resolve();

    expect(harness.api.saveEndpoints).toHaveBeenCalledWith(
      expect.objectContaining({ probeIntervalMinutes: 5 }),
    );

    const afterSave = render();
    const syncedInput = findAll(afterSave, (props) => props.id === "probe-interval")[0]!;
    const saveButtonAfter = findAll(afterSave, (props) => props.children === "Save" && Boolean(props.onClick))[0]!;
    expect(syncedInput.props.value).toBe(5);
    expect(saveButtonAfter.props.disabled).toBe(true);
  });
});
