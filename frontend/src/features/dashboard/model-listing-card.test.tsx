import { Children, isValidElement, type ReactElement, type ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DashboardModels } from "./types";

type Effect = () => void | (() => void);
type Props = {
  children?: ReactNode;
  disabled?: boolean;
  checked?: boolean;
  type?: string;
  onClick?: () => void;
  onChange?: (event: { target: { checked: boolean } }) => void;
};

const harness = vi.hoisted(() => ({
  states: [] as unknown[],
  stateIndex: 0,
  refs: [] as { current: unknown }[],
  refIndex: 0,
  effects: [] as Effect[],
  api: {
    dashboardModels: vi.fn<() => Promise<DashboardModels>>(),
    saveListedModels: vi.fn<(hidden: string[]) => Promise<{ hidden: string[] }>>(),
    refreshModels: vi.fn<() => Promise<{ refreshed: number; failed: string[]; models: number }>>(),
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

import { ModelListingCard } from "./components/model-listing-card";

const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
};

function render() {
  harness.stateIndex = 0;
  harness.refIndex = 0;
  harness.effects = [];
  return ModelListingCard({ onNotice: harness.onNotice });
}

function findAll(node: ReactNode, predicate: (props: Props) => boolean, out: ReactElement<Props>[] = []): ReactElement<Props>[] {
  for (const child of Children.toArray(node)) {
    if (!isValidElement<Props>(child)) continue;
    if (predicate(child.props)) out.push(child);
    findAll(child.props.children, predicate, out);
  }
  return out;
}

beforeEach(() => {
  vi.clearAllMocks();
  harness.states = [];
  harness.refs = [];
});

describe("ModelListingCard", () => {
  it("disables refresh during initial load and discards a stale initial response after refresh", async () => {
    const initialLoad = deferred<DashboardModels>();
    const refreshedLoad = deferred<DashboardModels>();
    harness.api.dashboardModels
      .mockReturnValueOnce(initialLoad.promise)
      .mockReturnValueOnce(refreshedLoad.promise);
    harness.api.refreshModels.mockResolvedValueOnce({ refreshed: 1, failed: [], models: 2 });

    const treeBeforeLoad = render();
    const refreshButton = findAll(treeBeforeLoad, (props) => Boolean(props.onClick))[0]!;
    expect(refreshButton.props.disabled).toBe(true);

    // Mount effect starts initial load.
    harness.effects[0]!();

    // Even if refresh is triggered directly while initialLoad is in flight,
    // loadIdRef invalidates the older initialLoad.
    refreshButton.props.onClick!();
    await Promise.resolve();
    refreshedLoad.resolve({
      models: [{ id: "claude-opus-5", key: "claude-opus-5", listed: true }],
      hidden: [],
    });
    await Promise.resolve();
    await Promise.resolve();

    // Stale initial load resolves last with old catalog: must be ignored.
    initialLoad.resolve({
      models: [{ id: "claude-old", key: "claude-old", listed: true }],
      hidden: [],
    });
    await Promise.resolve();

    const labels = findAll(render(), (props) => typeof props.children === "string").map((el) => el.props.children);
    expect(labels).toContain("claude-opus-5");
    expect(labels).not.toContain("claude-old");
  });

  it("checks hidden by model.key when listed is omitted", async () => {
    harness.api.dashboardModels.mockResolvedValueOnce({
      models: [{ id: "claude-sonnet-5.5", key: "claude-sonnet-5-5" }],
      hidden: ["claude-sonnet-5-5"],
    });

    render();
    harness.effects[0]!();
    await Promise.resolve();
    await Promise.resolve();

    const checkbox = findAll(render(), (props) => props.type === "checkbox")[0]!;
    expect(checkbox.props.checked).toBe(false);
  });
});
