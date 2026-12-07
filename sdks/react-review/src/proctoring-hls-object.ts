import type { FragmentLoaderContext, Loader, LoaderCallbacks, LoaderConfiguration, LoaderStats } from "hls.js";
import { remuxRecording } from "./proctoring-mp4-remux.js";

const MAX_OBJECT_BYTES = 512 * 1024 * 1024;
const MAX_INIT_BYTES = 2 * 1024 * 1024;

function join(parts: Uint8Array[]): ArrayBuffer {
  const bytes = new Uint8Array(parts.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    bytes.set(part, offset);
    offset += part.length;
  }
  return bytes.buffer;
}

class StorageResponseError extends Error {
  constructor(readonly status: number) { super("Recording storage rejected the request"); }
}

class FragmentedObject {
  private readonly controller = new AbortController();
  private reader?: ReadableStreamDefaultReader<Uint8Array>;
  private pending: Uint8Array = new Uint8Array();
  private nextBox?: { kind: string; header: Uint8Array; payloadLength: number };
  private converted?: AsyncGenerator<ArrayBuffer>;
  private bytesReceived = 0;
  readonly init: Promise<ArrayBuffer>;

  constructor(readonly url: string) {
    this.init = this.open();
  }

  cancel() {
    this.controller.abort();
    void this.reader?.cancel().catch(() => {});
    void this.converted?.return(undefined).catch(() => {});
  }

  private async open() {
    const response = await fetch(this.url, {
      signal: this.controller.signal, credentials: "omit", redirect: "error", cache: "no-store",
      referrerPolicy: "no-referrer",
    });
    if (response.status !== 200) {
      void response.body?.cancel().catch(() => {});
      throw new StorageResponseError(response.status);
    }
    if (!response.body || Number(response.headers.get("Content-Length")) > MAX_OBJECT_BYTES)
      throw new Error("Invalid recording object size");
    this.reader = response.body.getReader();

    const init = [];
    let hasType = false, hasMovie = false, bytes = 0;
    for (;;) {
      const box = await this.header();
      if (!box || bytes > MAX_INIT_BYTES)
        throw new Error("Missing fragmented recording initialization");
      if (box.kind === "mdat") return this.convert([...init, box.header]);
      if (box.kind === "moof") {
        if (!hasType || !hasMovie) throw new Error("Missing fragmented recording initialization");
        this.nextBox = box;
        return join(init);
      }
      bytes += box.header.length + box.payloadLength;
      if (bytes > MAX_INIT_BYTES) throw new Error("Recording initialization is too large");
      hasType ||= box.kind === "ftyp";
      hasMovie ||= box.kind === "moov";
      init.push(box.header, await this.read(box.payloadLength));
    }
  }

  private async convert(prefix: Uint8Array[]) {
    this.converted = remuxRecording(this.remaining(prefix));
    const init = await this.converted.next();
    if (init.done) throw new Error("Missing MP4 recording initialization");
    return init.value;
  }

  private async *remaining(prefix: Uint8Array[]): AsyncGenerator<Uint8Array> {
    yield* prefix;
    if (this.pending.length) yield this.pending;
    this.pending = new Uint8Array();
    for (;;) {
      this.controller.signal.throwIfAborted();
      const next = await this.reader!.read();
      if (next.done) return;
      this.bytesReceived += next.value.length;
      if (this.bytesReceived > MAX_OBJECT_BYTES) throw new Error("Recording object exceeds its limit");
      yield next.value;
    }
  }

  private async read(length: number, eofAllowed = false): Promise<Uint8Array<ArrayBuffer>> {
    if (length > MAX_OBJECT_BYTES) throw new Error("Recording object exceeds its limit");
    const result = new Uint8Array(length);
    let offset = 0;
    while (offset < length) {
      if (!this.pending.length) {
        const next = await this.reader!.read();
        if (next.done) {
          if (eofAllowed && offset === 0) return new Uint8Array();
          throw new Error("Truncated recording object");
        }
        this.bytesReceived += next.value.length;
        if (this.bytesReceived > MAX_OBJECT_BYTES) throw new Error("Recording object exceeds its limit");
        this.pending = next.value;
      }
      const take = Math.min(this.pending.length, length - offset);
      result.set(this.pending.subarray(0, take), offset);
      this.pending = this.pending.subarray(take);
      offset += take;
    }
    return result;
  }

  private async header() {
    const head = await this.read(8, true);
    if (!head.length) return undefined;
    const view = new DataView(head.buffer);
    const kind = String.fromCharCode(...head.subarray(4));
    let size = view.getUint32(0);
    let header: Uint8Array = head;
    if (size === 1) {
      const extended = await this.read(8);
      size = Number(new DataView(extended.buffer).getBigUint64(0));
      header = new Uint8Array(join([head, extended]));
    }
    if (size < header.length || size > MAX_OBJECT_BYTES) throw new Error("Invalid recording box length");
    return { kind, header, payloadLength: size - header.length };
  }

  async *media(): AsyncGenerator<ArrayBuffer> {
    await this.init;
    if (this.converted) {
      yield* this.converted;
      return;
    }
    let pieces: Uint8Array[] = [];
    let size = 0;
    let fragments = 0;
    for (let box = this.nextBox; box; box = await this.header()) {
      if (box.kind === "mfra" && !pieces.length) break;
      size += box.header.length + box.payloadLength;
      if (size > MAX_OBJECT_BYTES) throw new Error("Recording fragment exceeds its limit");
      pieces.push(box.header);
      if (box.kind === "moof" && fragments) {
        // hls.js releases the previous complete pair once it sees the next moof header.
        yield join(pieces);
        pieces = [];
      }
      pieces.push(await this.read(box.payloadLength));
      if (box.kind === "mdat") {
        yield join(pieces);
        pieces = [];
        size = 0;
        fragments++;
      }
    }
    if (!fragments || pieces.length) throw new Error("Incomplete fragmented recording");
  }
}

export function directFragmentLoader(resolve: (url: string, renew?: boolean) => Promise<string>): {
  FragmentLoader: new () => Loader<FragmentLoaderContext>;
  release: () => void;
} {
  type Transfer = { source: string; opened: Promise<FragmentedObject>; object?: FragmentedObject; users: number };
  let current: Transfer | undefined;
  const release = () => { current?.object?.cancel(); current = undefined; };
  const acquire = (source: string, rejected?: Transfer): Transfer => {
    if (current?.source === source && current !== rejected) return current;
    release();
    const transfer: Transfer = {
      source,
      users: 0,
      opened: resolve(source, Boolean(rejected)).then(url => {
        if (current !== transfer) throw new Error("Recording fragment cancelled");
        transfer.object = new FragmentedObject(url);
        return transfer.object;
      }),
    };
    current = transfer;
    return transfer;
  };

  class FragmentLoader implements Loader<FragmentLoaderContext> {
    context: FragmentLoaderContext | null = null;
    stats: LoaderStats = {
      aborted: false, loaded: 0, retry: 0, total: 0, chunkCount: 0, bwEstimate: 0,
      loading: { start: 0, first: 0, end: 0 }, parsing: { start: 0, end: 0 },
      buffering: { start: 0, first: 0, end: 0 },
    };
    private stop?: () => void;

    load(context: FragmentLoaderContext, config: LoaderConfiguration, callbacks: LoaderCallbacks<FragmentLoaderContext>) {
      this.context = context;
      const stats = this.stats;
      stats.loading.start = performance.now();
      const init = context.frag.sn === "initSegment";
      let transfer: Transfer | undefined;
      let readingMedia = false;
      let active = true;
      const detach = () => { if (transfer) transfer.users--; transfer = undefined; };
      const dispose = () => {
        active = false;
        detach();
        clearTimeout(timeout);
        this.stop = undefined;
      };
      const cancelObject = (force = false) => {
        if (transfer && current === transfer && (force || readingMedia || transfer.users === 1)) release();
      };
      const timeout = setTimeout(() => {
        cancelObject();
        dispose();
        callbacks.onTimeout(stats, context, null);
      }, config.timeout);
      this.stop = () => {
        stats.aborted = true;
        cancelObject();
        dispose();
        callbacks.onAbort?.(stats, context, null);
      };
      void (async () => {
        try {
          const loadInit = async (rejected?: Transfer) => {
            detach();
            transfer = acquire(context.url, rejected);
            transfer.users++;
            const stream = await transfer.opened;
            return { stream, data: await stream.init };
          };
          const { stream, data: initialization } = await loadInit().catch(error => {
            if (!active || !(error instanceof StorageResponseError) || ![401, 403].includes(error.status)) throw error;
            return loadInit(transfer);
          });
          if (!active) return;
          stats.loading.first = performance.now();

          let data = initialization;
          if (!init) {
            readingMedia = true;
            const chunks: Uint8Array[] = [];
            for await (const piece of stream.media()) {
              if (!active) return;
              stats.loaded += piece.byteLength;
              stats.chunkCount++;
              if (callbacks.onProgress) callbacks.onProgress(stats, context, piece, null);
              else chunks.push(new Uint8Array(piece));
            }
            data = join(chunks);
            cancelObject(true);
          } else {
            stats.loaded = data.byteLength;
          }
          stats.total = stats.loaded;
          stats.loading.end = performance.now();
          dispose();
          callbacks.onSuccess({ url: context.url, data, code: 200 }, stats, context, null);
        } catch (error) {
          if (!active) return;
          cancelObject();
          dispose();
          const code = error instanceof StorageResponseError ? error.status : 0;
          callbacks.onError({ code, text: "Recording fragment unavailable" }, context, null, stats);
        }
      })();
    }

    abort() { this.stop?.(); }
    destroy() { this.abort(); this.context = null; }
  }

  return { FragmentLoader, release };
}
