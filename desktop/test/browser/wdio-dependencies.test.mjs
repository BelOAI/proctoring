import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { ConfigParser } from "@wdio/config/node";
import { load, loadBuffer } from "cheerio";

test("the WDIO selector adapter still supports Cheerio after parser updates", () => {
  const $ = load("<section><button>Record</button></section>");
  assert.equal($("section > button").text(), "Record");
  assert.equal($("button:contains(Record)").length, 1);
  assert.equal($("button").is("section > button"), true);
});

test("WDIO DOM parsing honors declared encodings and the HTML fallback", () => {
  const declared = loadBuffer(Buffer.from('<meta charset="utf-8"><button>録画</button>'));
  assert.equal(declared("button").text(), "録画");
  const fallback = loadBuffer(Buffer.from("<button>Vidéo</button>", "latin1"));
  assert.equal(fallback("button").text(), "Vidéo");
});

test("WDIO discovers both installed Tauri scenarios with the embedded driver", async () => {
  const config = fileURLToPath(new URL("../../wdio.installed-e2e.conf.mjs", import.meta.url));
  const previous = process.env.PROCTORING_WDIO_APPLICATION;
  process.env.PROCTORING_WDIO_APPLICATION = process.execPath;
  try {
    const parser = new ConfigParser(config);
    await parser.initialize();
    assert.equal(parser.getConfig().services[0][1].driverProvider, "embedded");
    assert.equal(parser.getCapabilities(0)["tauri:options"].application, process.execPath);
    const specs = parser.getSpecs();
    for (const name of ["virtual-qualification.spec.mjs", "demo-bench.spec.mjs"]) {
      assert.ok(specs.some(path => path.endsWith(name)), name);
    }
  } finally {
    if (previous === undefined) delete process.env.PROCTORING_WDIO_APPLICATION;
    else process.env.PROCTORING_WDIO_APPLICATION = previous;
  }
});
