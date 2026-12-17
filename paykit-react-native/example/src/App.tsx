// One screen: run the smoke steps, read pass/fail rows.
import React, { useCallback, useEffect, useMemo, useState } from 'react';
import {
  ActivityIndicator,
  Platform,
  Pressable,
  SafeAreaView,
  ScrollView,
  StatusBar,
  StyleSheet,
  Text,
  View,
  useColorScheme,
} from 'react-native';

import { parseLaunchConfig, type LaunchProps } from './launchConfig';
import { STEPS, runSmoke, type StepResult, type StepStatus } from './smoke';

const LIGHT = {
  background: '#EDF1F0',
  surface: '#FFFFFF',
  ink: '#18201D',
  muted: '#5D6964',
  line: '#D3DBD8',
  accent: '#24476B',
  onAccent: '#FFFFFF',
  pass: '#1E7A4C',
  fail: '#B42318',
};
const DARK: typeof LIGHT = {
  background: '#111614',
  surface: '#1B2220',
  ink: '#E4EAE7',
  muted: '#94A19B',
  line: '#2C3532',
  accent: '#8DB4DD',
  onAccent: '#0E1A26',
  pass: '#5CC48D',
  fail: '#F2867A',
};
type Palette = typeof LIGHT;

const STATUS: Record<
  StepStatus,
  { mark: string; label: string; color: keyof Palette }
> = {
  pending: { mark: '\u00b7', label: 'Not run', color: 'muted' },
  running: { mark: '', label: 'Running', color: 'muted' },
  pass: { mark: '\u2713', label: 'Passed', color: 'pass' },
  fail: { mark: '\u2715', label: 'Failed', color: 'fail' },
};

function initialRows(): StepResult[] {
  return STEPS.map(({ name, title }) => ({
    name,
    title,
    status: 'pending',
    reason: '',
  }));
}

type Counts = { total: number; done: number; failed: number };

function countRows(rows: StepResult[]): Counts {
  const counts = { total: rows.length, done: 0, failed: 0 };
  for (const { status } of rows) {
    if (status === 'pass' || status === 'fail') {
      counts.done += 1;
    }
    if (status === 'fail') {
      counts.failed += 1;
    }
  }
  return counts;
}

function verdict({ total, done, failed }: Counts, running: boolean): string {
  if (running) {
    return `Running step ${Math.min(done + 1, total)} of ${total}`;
  }
  if (done === 0) {
    return 'Not run yet';
  }
  if (failed > 0) {
    return failed === 1 ? '1 step failed' : `${failed} steps failed`;
  }
  return 'All steps passed';
}

// Module scope, not component state: a remounted App must not start a
// second autorun in the same process.
let autorunStarted = false;

export default function App(props: LaunchProps): React.JSX.Element {
  const colors = useColorScheme() === 'dark' ? DARK : LIGHT;
  const styles = useMemo(() => makeStyles(colors), [colors]);
  const [rows, setRows] = useState<StepResult[]>(initialRows);
  const [running, setRunning] = useState(false);

  const run = useCallback(async () => {
    setRunning(true);
    setRows(initialRows());
    try {
      await runSmoke((result) =>
        setRows((current) =>
          current.map((row) => (row.name === result.name ? result : row))
        )
      );
    } finally {
      setRunning(false);
    }
  }, []);

  const { autorun } = parseLaunchConfig(props);
  useEffect(() => {
    if (autorun && !autorunStarted) {
      autorunStarted = true;
      run();
    }
  }, [autorun, run]);

  const counts = countRows(rows);
  const finished = !running && counts.done > 0;

  return (
    <SafeAreaView style={styles.screen}>
      <StatusBar
        barStyle={colors === DARK ? 'light-content' : 'dark-content'}
      />
      <ScrollView contentContainerStyle={styles.content}>
        <Text style={styles.title} accessibilityRole="header">
          Paykit smoke test
        </Text>
        <Text
          style={[
            styles.verdict,
            finished && {
              color: counts.failed > 0 ? colors.fail : colors.pass,
            },
          ]}
          accessibilityLiveRegion="polite"
        >
          {verdict(counts, running)}
        </Text>

        <View style={styles.panel}>
          <Text style={styles.hint}>
            Runs a test checkout inside the app, with a test payment method. No
            network is used and no funds move.
          </Text>

          <Pressable
            onPress={run}
            disabled={running}
            accessibilityRole="button"
            accessibilityState={{ disabled: running, busy: running }}
            style={({ pressed }) => [
              styles.button,
              (pressed || running) && styles.buttonDimmed,
            ]}
          >
            <Text style={styles.buttonText}>
              {running ? 'Running smoke test' : 'Run smoke test'}
            </Text>
          </Pressable>
        </View>

        <View style={styles.steps}>
          {rows.map((row) => (
            <View
              key={row.name}
              style={styles.step}
              accessible
              accessibilityLabel={`${row.title}: ${STATUS[row.status].label}${
                row.reason ? `, ${row.reason}` : ''
              }`}
            >
              <View style={styles.mark}>
                {row.status === 'running' ? (
                  <ActivityIndicator size="small" color={colors.accent} />
                ) : (
                  <Text
                    style={[
                      styles.markText,
                      { color: colors[STATUS[row.status].color] },
                    ]}
                  >
                    {STATUS[row.status].mark}
                  </Text>
                )}
              </View>
              <View style={styles.stepBody}>
                <Text style={styles.stepTitle}>{row.title}</Text>
                {row.reason ? (
                  <Text
                    style={[
                      styles.stepReason,
                      row.status === 'fail' && { color: colors.fail },
                    ]}
                  >
                    {row.reason}
                  </Text>
                ) : null}
              </View>
            </View>
          ))}
        </View>
      </ScrollView>
    </SafeAreaView>
  );
}

function makeStyles(colors: Palette) {
  return StyleSheet.create({
    screen: {
      flex: 1,
      backgroundColor: colors.background,
      // Android draws edge to edge when targeting SDK 36, and SafeAreaView
      // only insets on iOS.
      paddingTop: Platform.OS === 'android' ? StatusBar.currentHeight : 0,
    },
    content: { padding: 20, paddingBottom: 48, gap: 20 },
    title: { fontSize: 15, fontWeight: '600', color: colors.muted },
    verdict: {
      fontSize: 34,
      lineHeight: 40,
      fontWeight: '700',
      letterSpacing: -0.5,
      color: colors.ink,
      fontVariant: ['tabular-nums'],
    },
    panel: {
      backgroundColor: colors.surface,
      borderRadius: 14,
      padding: 16,
      gap: 12,
    },
    hint: { fontSize: 14, lineHeight: 20, color: colors.muted },
    button: {
      minHeight: 48,
      borderRadius: 10,
      alignItems: 'center',
      justifyContent: 'center',
      backgroundColor: colors.accent,
    },
    buttonDimmed: { opacity: 0.6 },
    buttonText: { fontSize: 16, fontWeight: '600', color: colors.onAccent },
    steps: { gap: 2 },
    step: {
      flexDirection: 'row',
      gap: 12,
      paddingVertical: 12,
      borderBottomWidth: StyleSheet.hairlineWidth,
      borderBottomColor: colors.line,
    },
    mark: { width: 24, alignItems: 'center', paddingTop: 1 },
    markText: { fontSize: 18, fontWeight: '700' },
    stepBody: { flex: 1, gap: 2 },
    stepTitle: { fontSize: 16, lineHeight: 22, color: colors.ink },
    stepReason: { fontSize: 13, lineHeight: 18, color: colors.muted },
  });
}
