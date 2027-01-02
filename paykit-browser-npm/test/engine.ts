import { paykitCalls, walletCalls, type PaykitCalls, type WalletCalls } from "../src/calls.js";
import type { Engine, EngineWallet } from "../src/bridge/serve.js";

type Name = keyof PaykitCalls | keyof WalletCalls;

/** What a stand-in does for some calls, each given the arguments that the module would get. */
export type Scripted = Partial<Record<Name, (...args: never[]) => unknown>>;

/**
 * A stand-in for the WebAssembly module. A call without a script answers `undefined`, and the two that
 * open a wallet answer one whose calls have the same scripts.
 */
export function standIn(scripts: Scripted = {}): Engine {
  const scripted = (names: object, otherwise?: unknown) => {
    const call = (name: string) => [
      name,
      (...args: unknown[]) => {
        const script = scripts[name as Name] as ((...args: unknown[]) => unknown) | undefined;
        return script ? script(...args) : otherwise;
      },
    ];
    return Object.fromEntries(Object.keys(names).map(call)) as unknown;
  };
  const wallet = scripted(walletCalls) as EngineWallet;
  const { completeEnrollment, openWallet, ...others } = paykitCalls;
  return {
    ...(scripted(others) as Engine),
    ...(scripted({ completeEnrollment, openWallet }, wallet) as Engine),
  };
}
