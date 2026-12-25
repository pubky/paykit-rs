// An in-memory WalletStore: the port of the Kotlin consumers' EnrollmentStore
// (paykit-ffi/tests/hosts/WalletConsumer.kt), without its fault injection.
//
// TEST ONLY. It keeps nothing across launches and nothing is encrypted. A
// real app's store must be synchronous, encrypted, atomic and durable, and
// exclude other processes' writers too; see the package README, "The store".
import {
  StorageError,
  StoreEntry,
  StoreWrite_Tags,
  type StoreWrite,
  type WalletStore,
} from '@synonymdev/react-native-paykit';

type Row = { key: Uint8Array; value: Uint8Array };

function bytes(buffer: ArrayBuffer): Uint8Array {
  return new Uint8Array(buffer.slice(0));
}

function copy(row: Uint8Array): ArrayBuffer {
  return row.slice().buffer;
}

/** Compares as unsigned bytes, as the store's scan order requires. */
export function compareBytes(a: Uint8Array, b: Uint8Array): number {
  const length = Math.min(a.length, b.length);
  for (let index = 0; index < length; index++) {
    const difference = a[index]! - b[index]!;
    if (difference !== 0) {
      return difference;
    }
  }
  return a.length - b.length;
}

function hasPrefix(key: Uint8Array, prefix: Uint8Array): boolean {
  return (
    key.length >= prefix.length &&
    prefix.every((byte, index) => key[index] === byte)
  );
}

function equal(a: Uint8Array, b: Uint8Array): boolean {
  return compareBytes(a, b) === 0;
}

/**
 * Rows are keyed by namespace, then by the key's hex. Every value is copied
 * in and out, so the wallet's buffers and the store's never alias.
 */
export class InMemoryWalletStore implements WalletStore {
  private readonly rows = new Map<string, Map<string, Row>>();
  private readonly owners = new Map<string, Uint8Array>();

  private namespaceRows(namespace: string): Map<string, Row> {
    let rows = this.rows.get(namespace);
    if (!rows) {
      rows = new Map();
      this.rows.set(namespace, rows);
    }
    return rows;
  }

  private static id(key: Uint8Array): string {
    return Array.from(key, (byte) => byte.toString(16).padStart(2, '0')).join(
      ''
    );
  }

  private owns(namespace: string, owner: ArrayBuffer): boolean {
    const current = this.owners.get(namespace);
    return current !== undefined && equal(current, new Uint8Array(owner));
  }

  get(namespace: string, key: ArrayBuffer): ArrayBuffer | undefined {
    const row = this.rows
      .get(namespace)
      ?.get(InMemoryWalletStore.id(new Uint8Array(key)));
    return row && copy(row.value);
  }

  scan(
    namespace: string,
    prefix: ArrayBuffer,
    after: ArrayBuffer | undefined,
    limit: number
  ): Array<StoreEntry> {
    const wanted = new Uint8Array(prefix);
    const start = after === undefined ? undefined : new Uint8Array(after);
    return [...(this.rows.get(namespace)?.values() ?? [])]
      .filter(
        ({ key }) =>
          hasPrefix(key, wanted) &&
          (start === undefined || compareBytes(key, start) > 0)
      )
      .sort((a, b) => compareBytes(a.key, b.key))
      .slice(0, limit)
      .map(({ key, value }) =>
        StoreEntry.create({ key: copy(key), value: copy(value) })
      );
  }

  acquire(namespace: string, owner: ArrayBuffer): boolean {
    if (this.owners.has(namespace)) {
      return false;
    }
    this.owners.set(namespace, bytes(owner));
    return true;
  }

  release(namespace: string, owner: ArrayBuffer): void {
    if (this.owns(namespace, owner)) {
      this.owners.delete(namespace);
    }
  }

  commitIf(
    namespace: string,
    owner: ArrayBuffer,
    writes: Array<StoreWrite>
  ): boolean {
    if (!this.owns(namespace, owner)) {
      return false;
    }
    // Writes arrive redacted: each field reads by name only.
    const rows = this.namespaceRows(namespace);
    for (const write of writes) {
      switch (write.tag) {
        case StoreWrite_Tags.Put: {
          const key = bytes(write.inner.key);
          rows.set(InMemoryWalletStore.id(key), {
            key,
            value: bytes(write.inner.value),
          });
          break;
        }
        case StoreWrite_Tags.Delete:
          rows.delete(InMemoryWalletStore.id(new Uint8Array(write.inner.key)));
          break;
        case StoreWrite_Tags.DeletePrefix: {
          const prefix = new Uint8Array(write.inner.prefix);
          for (const [id, row] of rows) {
            if (hasPrefix(row.key, prefix)) {
              rows.delete(id);
            }
          }
          break;
        }
      }
    }
    return true;
  }
}

/** A store whose reads can be made to fail with its own declared error. */
export class UnreadableStore extends InMemoryWalletStore {
  unreadable = false;

  get(namespace: string, key: ArrayBuffer): ArrayBuffer | undefined {
    if (this.unreadable) {
      throw new StorageError.Unavailable();
    }
    return super.get(namespace, key);
  }
}
