import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { resolve } from "node:path";

const [sourcePath, fn, inputsPath] = process.argv.slice(2);
const inputs = JSON.parse(readFileSync(inputsPath, "utf8"));
const result = { load_error: null, outputs: [] };
let target;
try {
  const module = await import(pathToFileURL(resolve(sourcePath)).href);
  target = module[fn];
  if (typeof target !== "function") throw new ReferenceError(`function ${fn} is not defined`);
} catch (error) {
  result.load_error = `${error?.name ?? "Error"}: ${error?.message ?? error}`;
}
if (!result.load_error) {
  for (const args of inputs) {
    try {
      const value = target(...args);
      result.outputs.push(
        value === undefined ? { ok: false, error: "undefined result" } : { ok: true, value },
      );
    } catch (error) {
      result.outputs.push({ ok: false, error: `${error?.name ?? "Error"}: ${error?.message}` });
    }
  }
}
process.stdout.write(JSON.stringify(result));
