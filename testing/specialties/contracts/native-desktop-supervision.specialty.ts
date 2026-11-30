import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { defineSpecialty } from "../../framework/public.ts";

// Compile the desktop's actual portable supervision module and its existing
// native proof, IPC serialization and process-identity tests without Tauri.
defineSpecialty({
  id: "specialty.contracts.native-desktop-supervision",
  title: "The portable desktop supervision module uses the shared loopback proof",
  oracle: "The desktop module's native vectors and loopback tests execute with no failures",
  catches: ["desktop admission includes the reusable bearer", "incorrect listener identity", "desktop wire-proof byte drift"],
  tags: ["contract", "native-crypto", "desktop-supervision"], llm: { default: "none" },
  expectedDurationMs: 30000, timeoutMs: 240000,
  resources: { environments: 1, cpu: 2, memoryMb: 2048, io: 1, browser: 0 },
  surfaces: ["desktop-supervision", "native-intrinsic"],
}, async t => {
  const { stdout } = await promisify(execFile)("cargo", [
    "test", "--locked", "--profile", "iterate", "-p", "genet-frontdoor", "--test", "desktop_supervision",
  ], { cwd: t.openRoot, timeout: 220000, maxBuffer: 4 * 1024 * 1024 });
  const result = stdout.match(/test result: ok\. ([1-9]\d*) passed; 0 failed/);
  t.assertions.assert(!!result, "desktop supervision tests did not pass: " + stdout.slice(-3000));
  t.note("validated portable desktop supervision tests=" + result![1]);
});
