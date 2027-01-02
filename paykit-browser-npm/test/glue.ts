// A stand-in for the JavaScript that wasm-bindgen writes, which the tests load in its place.
import { standIn } from "./engine.js";

/** What `init` was given, each time. */
export const loads: unknown[] = [];

export default function init(from: unknown): Promise<void> {
  loads.push(from);
  return Promise.resolve();
}

export const {
  acceptApproval,
  beginEnrollment,
  completeEnrollment,
  openWallet,
  prepareEnrollment,
} = standIn({ beginEnrollment: () => "begun" });
