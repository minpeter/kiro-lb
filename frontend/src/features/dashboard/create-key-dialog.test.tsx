import { Children, isValidElement, type ReactElement, type ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { KeyLimitsPatch } from "./types";

type Effect = () => void | (() => void);
type Props = {
  children?: ReactNode;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  showCloseButton?: boolean;
  onEscapeKeyDown?: (event: { preventDefault: () => void }) => void;
  onPointerDownOutside?: (event: { preventDefault: () => void }) => void;
  onSubmit?: (event: { preventDefault: () => void }) => void;
  onChange?: (event: { target: { value: string } }) => void;
  id?: string;
  value?: string;
  readOnly?: boolean;
  disabled?: boolean;
};

const harness = vi.hoisted(() => ({
  states: [] as unknown[],
  stateIndex: 0,
  refs: [] as { current: unknown }[],
  refIndex: 0,
  effects: [] as Effect[],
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
  useEffect: (effect: Effect) => {
    harness.effects.push(effect);
  },
}));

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

import { CreateKeyDialog } from "./components/create-key-dialog";

const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
};

function find(node: ReactNode, predicate: (props: Props) => boolean): ReactElement<Props> | undefined {
  for (const child of Children.toArray(node)) {
    if (!isValidElement<Props>(child)) continue;
    if (predicate(child.props)) return child;
    const nested = find(child.props.children, predicate);
    if (nested) return nested;
  }
}

const onOpenChange = vi.fn();
const onCreate = vi.fn<(name: string, limits: KeyLimitsPatch) => Promise<string>>();

function render(open: boolean) {
  harness.stateIndex = 0;
  harness.refIndex = 0;
  harness.effects = [];
  return CreateKeyDialog({ open, onOpenChange, onCreate });
}

function runOpenEffect(open: boolean) {
  render(open);
  harness.effects[0]!();
}

beforeEach(() => {
  vi.clearAllMocks();
  harness.states = [];
  harness.refs = [];
  vi.stubGlobal("window", { clearTimeout: vi.fn(), setTimeout: vi.fn() });
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("CreateKeyDialog", () => {
  it("blocks closing via dialog controls while key creation is in flight", async () => {
    const pending = deferred<string>();
    onCreate.mockReturnValueOnce(pending.promise);

    runOpenEffect(true);
    find(render(true), (props) => props.id === "create-key-name")!.props.onChange!({
      target: { value: "ci-runner" },
    });
    const submitPromise = find(render(true), (props) => Boolean(props.onSubmit))!.props.onSubmit!({
      preventDefault: () => undefined,
    });

    const tree = render(true);
    const dialog = tree as ReactElement<Props>;
    const content = find(tree, (props) => props.showCloseButton !== undefined)!;
    expect(content.props.showCloseButton).toBe(false);

    dialog.props.onOpenChange!(false);
    expect(onOpenChange).not.toHaveBeenCalled();

    const preventEscape = vi.fn();
    content.props.onEscapeKeyDown!({ preventDefault: preventEscape });
    expect(preventEscape).toHaveBeenCalledOnce();

    const preventOutside = vi.fn();
    content.props.onPointerDownOutside!({ preventDefault: preventOutside });
    expect(preventOutside).toHaveBeenCalledOnce();

    pending.resolve("kiro-secret-1");
    await submitPromise;

    const revealed = find(render(true), (props) => props.id === "created-key-value");
    expect(revealed?.props.value).toBe("kiro-secret-1");

    (render(true) as ReactElement<Props>).props.onOpenChange!(false);
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("ignores a stale key creation response after an external close and reopen", async () => {
    const first = deferred<string>();
    const second = deferred<string>();
    onCreate.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);

    // Session 1: submit key 1.
    runOpenEffect(true);
    find(render(true), (props) => props.id === "create-key-name")!.props.onChange!({
      target: { value: "first-key" },
    });
    const submit1 = find(render(true), (props) => Boolean(props.onSubmit))!.props.onSubmit!({
      preventDefault: () => undefined,
    });

    // External close + reopen into Session 2 while key 1 is still in flight.
    runOpenEffect(false);
    runOpenEffect(true);

    // Submit key 2 in Session 2.
    find(render(true), (props) => props.id === "create-key-name")!.props.onChange!({
      target: { value: "second-key" },
    });
    const submit2 = find(render(true), (props) => Boolean(props.onSubmit))!.props.onSubmit!({
      preventDefault: () => undefined,
    });

    // Session 1 resolves late: must neither reveal key 1 nor unlock Session 2.
    first.resolve("secret-from-session-1");
    await submit1;
    expect(find(render(true), (props) => props.id === "created-key-value")).toBeUndefined();
    expect(find(render(true), (props) => props.id === "create-key-name")?.props.disabled).toBe(true);

    // Session 2 resolves: reveals key 2 cleanly.
    second.resolve("secret-from-session-2");
    await submit2;
    expect(find(render(true), (props) => props.id === "created-key-value")?.props.value).toBe("secret-from-session-2");
  });
});
