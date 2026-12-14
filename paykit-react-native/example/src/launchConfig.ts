// Launch configuration for the smoke harness.
//
// iOS passes launch arguments (`-paykitAutorun true`) through NSUserDefaults
// and Android passes intent string extras (`--es paykitAutorun true`). The
// native entry points (AppDelegate.swift, MainActivity.kt) copy the keys below
// into the root component's initial props, so both platforms arrive here the
// same way.

export type LaunchConfig = {
  /** Run every smoke step at launch, without taps. */
  autorun: boolean;
};

/** Initial props the native entry points may set. All values are strings. */
export const LAUNCH_KEYS = ['paykitAutorun'] as const;

export type LaunchProps = Partial<Record<(typeof LAUNCH_KEYS)[number], string>>;

export function parseLaunchConfig(props: LaunchProps): LaunchConfig {
  return {
    autorun: props.paykitAutorun === 'true' || props.paykitAutorun === '1',
  };
}
