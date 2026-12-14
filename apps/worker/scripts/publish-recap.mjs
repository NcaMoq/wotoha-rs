import { readFile } from "node:fs/promises";
import { resolve } from "node:path";

const [kind, filePath] = process.argv.slice(2);
if (!new Set(["guild", "user"]).has(kind) || !filePath) {
  throw new Error("usage: npm run recap:publish -- <guild|user> <recap.json>");
}

const varsPath = resolve(".dev.vars");
const varsText = await readFile(varsPath, "utf8");
const localVars = Object.fromEntries(
  varsText.split(/\r?\n/u).filter((line) => line && !line.startsWith("#")).map((line) => {
    const separator = line.indexOf("=");
    return separator < 0 ? [line, ""] : [line.slice(0, separator), line.slice(separator + 1)];
  }),
);
const token = process.env.INTERNAL_BOT_TOKEN ?? localVars.INTERNAL_BOT_TOKEN;
if (typeof token !== "string" || token.length < 32) throw new Error("INTERNAL_BOT_TOKEN is not configured");

const endpoint = new URL(process.env.WOTOHA_RECAP_PUBLISH_URL ?? "http://127.0.0.1:8787");
if (endpoint.protocol !== "http:" || !["127.0.0.1", "localhost", "[::1]"].includes(endpoint.hostname)) {
  throw new Error("this helper only publishes to a local Wrangler server");
}

const payload = JSON.parse(await readFile(resolve(filePath), "utf8"));
if (!/^\d{1,20}$/u.test(payload.guild_id ?? "") || !Number.isSafeInteger(payload.year)) {
  throw new Error("recap JSON is missing guild_id or year");
}
if (kind === "user" && !/^\d{1,20}$/u.test(payload.user_id ?? "")) {
  throw new Error("My Recap JSON is missing user_id");
}

const response = await fetch(new URL(`/internal/recaps/${kind}`, endpoint), {
  method: "POST",
  headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
  body: JSON.stringify(payload),
});
if (!response.ok) {
  let code = `http_${response.status}`;
  try { code = (await response.json()).error?.code ?? code; } catch { /* keep status */ }
  throw new Error(`recap publish failed: ${code}`);
}
console.log(JSON.stringify({ saved: true, kind, year: payload.year }));
