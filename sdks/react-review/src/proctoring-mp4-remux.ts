async function packageRecording(input: AsyncIterable<Uint8Array>) {
  const { createFile, MP4BoxBuffer } = await import("mp4box");
  const chunks: Uint8Array[] = [];
  let length = 0;
  for await (const chunk of input) {
    chunks.push(chunk);
    length += chunk.byteLength;
  }
  const data = new MP4BoxBuffer(length);
  const bytes = new Uint8Array(data);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  chunks.length = 0;

  const file = createFile(true);
  const segments: ArrayBuffer[] = [];
  let initialization: ArrayBuffer | undefined;
  let failed = false;

  file.onError = () => { failed = true; };
  file.onReady = (info) => {
    const [track] = info.tracks;
    if (info.tracks.length !== 1 || !track || !/^(avc[13]|mp4a)\./.test(track.codec) ||
        track.duration <= 0 || track.timescale <= 0 || track.nb_samples <= 0) {
      failed = true;
      return;
    }
    const samples = Math.max(1, Math.ceil(track.nb_samples * track.timescale / track.duration / 2));
    file.setSegmentOptions(track.id, undefined, { nbSamples: samples, rapAlignement: false });
    initialization = file.initializeSegmentation().buffer;
    file.start();
  };
  file.onSegment = (track, _user, buffer, nextSample) => {
    segments.push(buffer);
    file.releaseUsedSamples(track, nextSample);
  };

  try {
    file.appendBuffer(data);
    file.flush();
    if (failed || !initialization || !segments.length) throw new Error("Unsupported or incomplete MP4 recording");
  } finally {
    file.stop();
  }
  return { initialization, segments };
}

export async function* remuxRecording(input: AsyncIterable<Uint8Array>): AsyncGenerator<ArrayBuffer> {
  const { initialization, segments } = await packageRecording(input);
  yield initialization;
  while (segments.length) yield segments.shift()!;
}
