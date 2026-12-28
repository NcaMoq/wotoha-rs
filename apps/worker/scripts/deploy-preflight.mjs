import { readFileSync, existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const workerDir = resolve(scriptDir, "..");
const environment = process.argv[2];
const requireSecrets = process.argv.includes("--require-secrets");

if (environment !== "production") {
  console.error("Usage: node scripts/deploy-preflight.mjs production [--require-secrets]");
  process.exit(2);
}

const expected = {
  name: "wotoha-web",
  database: "wotoha-production",
  secretFile: ".secrets.production",
  webOrigin: "https://wotoha.ncamoq.com",
  webAppEnabled: "false",
};
const configPath = resolve(workerDir, "wrangler.production.toml");
const issues = [];

function readQuotedValue(config, key) {
  const match = config.match(new RegExp(`^${key}\\s*=\\s*"([^"]*)"\\s*$`, "m"));
  return match?.[1] ?? null;
}

if (!existsSync(configPath)) {
  issues.push(`Missing ${configPath}`);
} else {
  const config = readFileSync(configPath, "utf8");
  const name = readQuotedValue(config, "name");
  const accountId = readQuotedValue(config, "account_id");
  const database = readQuotedValue(config, "database_name");
  const databaseId = readQuotedValue(config, "database_id");
  const webOrigin = readQuotedValue(config, "WEB_ORIGIN");
  const redirectUri = readQuotedValue(config, "DISCORD_REDIRECT_URI");
  const clientId = readQuotedValue(config, "DISCORD_CLIENT_ID");
  const webAppEnabled = readQuotedValue(config, "WEB_APP_ENABLED");

  if (name !== expected.name) issues.push(`Worker name must be ${expected.name}.`);
  if (!accountId || !/^[0-9a-f]{32}$/iu.test(accountId)) issues.push("Set account_id to the 32-character Cloudflare account ID.");
  if (database !== expected.database) issues.push(`D1 database_name must be ${expected.database}.`);
  if (!/\[\[routes\]\]\s*pattern\s*=\s*"wotoha\.ncamoq\.com"\s*custom_domain\s*=\s*true/u.test(config)) {
    issues.push("Configure wotoha.ncamoq.com as a Worker custom domain.");
  }
  if (!databaseId || !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/iu.test(databaseId) || /^0{8}(?:-0{4}){3}-0{12}$/u.test(databaseId)) {
    issues.push("Replace database_id with the real D1 UUID.");
  }

  try {
    const origin = new URL(webOrigin ?? "");
    if (origin.origin !== expected.webOrigin || webOrigin !== expected.webOrigin) {
      issues.push(`Set WEB_ORIGIN to ${expected.webOrigin}.`);
    }
    const expectedRedirect = new URL("/api/auth/discord/callback", expected.webOrigin).toString();
    if (redirectUri !== expectedRedirect) issues.push("DISCORD_REDIRECT_URI must be WEB_ORIGIN + /api/auth/discord/callback.");
  } catch {
    issues.push(`Set WEB_ORIGIN to ${expected.webOrigin}.`);
  }

  if (!clientId || !/^\d{17,20}$/u.test(clientId)) issues.push("Set DISCORD_CLIENT_ID to the Discord application ID.");
  if (webAppEnabled !== expected.webAppEnabled) issues.push("Keep WEB_APP_ENABLED=false in the production Worker configuration.");
  if (!/required\s*=\s*\[[^\]]*"SESSION_HISTORY_TOKEN"/u.test(config)) issues.push("Declare SESSION_HISTORY_TOKEN as a required production Worker secret.");
}

const webOutput = resolve(workerDir, "../web/dist/index.html");
const migrationDir = resolve(workerDir, "../../crates/wotoha-telemetry/migrations/d1");
if (!existsSync(webOutput)) issues.push("Build the Astro site first; apps/web/dist/index.html is missing.");
if (!existsSync(migrationDir)) issues.push("D1 migration directory is missing.");

if (requireSecrets) {
  const secretPath = resolve(workerDir, expected.secretFile);
  if (!existsSync(secretPath)) {
    issues.push(`Create ignored ${expected.secretFile} with the required Worker secrets.`);
  } else {
    const secretText = readFileSync(secretPath, "utf8");
    const secretValues = new Map(secretText.split(/\r?\n/u)
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith("#") && line.includes("="))
      .map((line) => {
        const separator = line.indexOf("=");
        return [line.slice(0, separator).trim(), line.slice(separator + 1).trim().replace(/^['"]|['"]$/gu, "")];
      }));
    for (const key of ["INTERNAL_BOT_TOKEN", "SESSION_HISTORY_TOKEN", "DISCORD_CLIENT_SECRET", "SESSION_ENCRYPTION_KEY", "DISCORD_BOT_TOKEN"]) {
      if (!secretValues.get(key) || secretValues.get(key).startsWith("REPLACE_")) issues.push(`Set ${key} in ${expected.secretFile}.`);
    }
    if ((secretValues.get("SESSION_HISTORY_TOKEN") ?? "").length < 32) issues.push(`SESSION_HISTORY_TOKEN in ${expected.secretFile} must be at least 32 characters.`);
    if (secretValues.get("SESSION_HISTORY_TOKEN") === secretValues.get("INTERNAL_BOT_TOKEN")) {
      issues.push(`SESSION_HISTORY_TOKEN in ${expected.secretFile} must be different from INTERNAL_BOT_TOKEN.`);
    }
    const sessionKey = secretValues.get("SESSION_ENCRYPTION_KEY") ?? "";
    if (sessionKey) {
      try {
        const decoded = Buffer.from(sessionKey, "base64url");
        if (decoded.byteLength !== 32 || decoded.toString("base64url") !== sessionKey) {
          issues.push(`SESSION_ENCRYPTION_KEY in ${expected.secretFile} must encode exactly 32 bytes as unpadded base64url.`);
        }
      } catch {
        issues.push(`SESSION_ENCRYPTION_KEY in ${expected.secretFile} must encode exactly 32 bytes as unpadded base64url.`);
      }
    }
  }
}

if (issues.length) {
  console.error(`Deployment preflight blocked for ${environment}:`);
  for (const issue of issues) console.error(`- ${issue}`);
  process.exit(1);
}

console.log(`Deployment configuration preflight passed for ${environment}. Secret values were not printed.`);
