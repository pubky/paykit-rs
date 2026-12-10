import { spawnSync } from 'node:child_process';
import {
  copyFileSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
} from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  CALL_ERROR,
  CALL_UNEXPECTED_ERROR,
  type UniffiByteArray,
  uniffiTraitInterfaceCallWithError as runtimeCallWithError,
} from 'uniffi-bindgen-react-native';
import { MethodError } from '../generated/paykit';
import {
  CALLBACK_FAILURE,
  uniffiTraitInterfaceCall,
  uniffiTraitInterfaceCallAsync,
  uniffiTraitInterfaceCallAsyncWithError,
  uniffiTraitInterfaceCallWithError,
} from '../hostCallbacks';

// Runs the guarded wrappers, as the prepared bindings in src/generated/ call
// them, over ubrn's own runtime wrappers.

const HOST_TEXT = 'host secret';
const encode = (text: string): UniffiByteArray =>
  Uint8Array.from(Buffer.from(text));
const decode = (bytes: UniffiByteArray) => Buffer.from(bytes).toString();

// What a callback may throw or reject with that the method doesn't declare.
const UNDECLARED: Array<[string, unknown]> = [
  ['an Error', new Error(HOST_TEXT)],
  ['null', null],
  ['undefined', undefined],
  ['a string', HOST_TEXT],
  ['an object', { message: HOST_TEXT }],
];

function declaredError() {
  return new MethodError.NotSubmitted({ reason: HOST_TEXT });
}

/** The wrappers' handlers, and every text that was lowered. */
function handlers() {
  const lowered: string[] = [];
  const lower = (text: string) => {
    lowered.push(text);
    return encode(text);
  };
  const lowerError = jest.fn(() => encode('declared'));
  let answer: (status: [number, string]) => void = () => {};
  const answered = new Promise<[number, string]>((resolve) => {
    answer = resolve;
  });
  const handleError = jest.fn((code: number, buffer: UniffiByteArray) =>
    answer([code, decode(buffer)])
  );
  return {
    lowered,
    lowerError,
    handleError,
    answered,
    lowerString: lower,
  };
}

describe('host callback guards', () => {
  test.each(UNDECLARED)(
    'test_host_callbacks_sync_reports_%s_as_fixed_failure',
    (_, thrown) => {
      const h = handlers();
      uniffiTraitInterfaceCallWithError(
        () => {
          throw thrown;
        },
        jest.fn(),
        h.handleError,
        MethodError.instanceOf,
        h.lowerError,
        h.lowerString
      );
      expect(h.handleError).toHaveBeenCalledTimes(1);
      expect(h.handleError.mock.calls[0]?.[0]).toBe(CALL_UNEXPECTED_ERROR);
      expect(decode(h.handleError.mock.calls[0]![1])).toBe(CALLBACK_FAILURE);
      expect(h.lowered).toEqual([CALLBACK_FAILURE]);
      expect(h.lowerError).not.toHaveBeenCalled();
    }
  );

  test.each(UNDECLARED)(
    'test_host_callbacks_async_reports_rejected_%s_as_fixed_failure',
    async (_, thrown) => {
      const h = handlers();
      uniffiTraitInterfaceCallAsyncWithError(
        () => Promise.reject(thrown),
        jest.fn(),
        h.handleError,
        MethodError.instanceOf,
        h.lowerError,
        h.lowerString
      );
      await expect(h.answered).resolves.toEqual([
        CALL_UNEXPECTED_ERROR,
        CALLBACK_FAILURE,
      ]);
      expect(h.lowered).toEqual([CALLBACK_FAILURE]);
      expect(h.lowerError).not.toHaveBeenCalled();
    }
  );

  test('test_host_callbacks_async_reports_sync_throw_as_fixed_failure', async () => {
    const h = handlers();
    uniffiTraitInterfaceCallAsync(
      (): Promise<void> => {
        throw null;
      },
      jest.fn(),
      h.handleError,
      h.lowerString
    );
    await expect(h.answered).resolves.toEqual([
      CALL_UNEXPECTED_ERROR,
      CALLBACK_FAILURE,
    ]);
  });

  test('test_host_callbacks_without_error_type_report_fixed_failure', () => {
    const h = handlers();
    uniffiTraitInterfaceCall(
      () => {
        throw undefined;
      },
      jest.fn(),
      h.handleError,
      h.lowerString
    );
    expect(h.handleError).toHaveBeenCalledWith(
      CALL_UNEXPECTED_ERROR,
      encode(CALLBACK_FAILURE)
    );
  });

  test('test_host_callbacks_unguarded_null_throws_again', () => {
    // Why the guard exists: ubrn's own wrapper throws on a thrown null.
    const h = handlers();
    expect(() =>
      runtimeCallWithError(
        () => {
          throw null;
        },
        jest.fn(),
        h.handleError,
        MethodError.instanceOf,
        h.lowerError,
        h.lowerString
      )
    ).toThrow(TypeError);
    expect(h.handleError).not.toHaveBeenCalled();
  });

  test('test_host_callbacks_sync_passes_declared_error', () => {
    const h = handlers();
    const error = declaredError();
    uniffiTraitInterfaceCallWithError(
      () => {
        throw error;
      },
      jest.fn(),
      h.handleError,
      MethodError.instanceOf,
      h.lowerError,
      h.lowerString
    );
    expect(h.lowerError).toHaveBeenCalledWith(error);
    expect(h.handleError).toHaveBeenCalledWith(CALL_ERROR, encode('declared'));
    expect(h.lowered).toEqual([]);
  });

  test('test_host_callbacks_async_passes_declared_error', async () => {
    const h = handlers();
    const error = declaredError();
    uniffiTraitInterfaceCallAsyncWithError(
      () => Promise.reject(error),
      jest.fn(),
      h.handleError,
      MethodError.instanceOf,
      h.lowerError,
      h.lowerString
    );
    await expect(h.answered).resolves.toEqual([CALL_ERROR, 'declared']);
    expect(h.lowerError).toHaveBeenCalledWith(error);
    expect(h.lowered).toEqual([]);
  });

  test('test_host_callbacks_pass_result_and_signal', async () => {
    const h = handlers();
    const handleSuccess = jest.fn();
    uniffiTraitInterfaceCall(
      () => 7,
      handleSuccess,
      h.handleError,
      h.lowerString
    );
    expect(handleSuccess).toHaveBeenCalledWith(7);

    const makeCall = jest.fn<Promise<string>, [AbortSignal]>(() =>
      Promise.resolve('paid')
    );
    const paid = new Promise((resolve) => {
      uniffiTraitInterfaceCallAsync(
        makeCall,
        resolve,
        h.handleError,
        h.lowerString
      );
    });
    await expect(paid).resolves.toBe('paid');
    expect(makeCall.mock.calls[0]?.[0]).toBeInstanceOf(AbortSignal);
    expect(h.handleError).not.toHaveBeenCalled();
  });
});

describe('prepared generated bindings', () => {
  const generated = path.join(__dirname, '..', 'generated');
  const files = readdirSync(generated).filter((name) => name.endsWith('.ts'));

  test('test_host_callbacks_generated_bindings_need_no_preparation', () => {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'paykit-host-callbacks-'));
    try {
      for (const name of files) {
        copyFileSync(path.join(generated, name), path.join(dir, name));
      }
      const script = path.join(
        __dirname,
        '..',
        '..',
        'scripts',
        'prepare-bindings.mjs'
      );
      const result = spawnSync(process.execPath, [script, dir], {
        encoding: 'utf8',
      });
      expect(result.stderr).toBe('');
      expect(result.status).toBe(0);
      for (const name of files) {
        expect(readFileSync(path.join(dir, name), 'utf8')).toBe(
          readFileSync(path.join(generated, name), 'utf8')
        );
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
