import { accessSync, constants, existsSync, lstatSync, mkdirSync, readFileSync, readlinkSync, symlinkSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, resolve, join } from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const workerDirectory = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const repositoryDirectory = resolve(workerDirectory, "../..");
const localDataDirectory = resolve(workerDirectory, ".wrangler/local-bot-data");
function readVariables(path) {
  const text = readFileSync(path, "utf8");
  return Object.fromEntries(
    text.split(/\r?\n/u).filter((line) => line && !line.trimStart().startsWith("#")).map((line) => {
    const separator = line.indexOf("=");
    return separator < 0 ? [line, ""] : [line.slice(0, separator), line.slice(separator + 1)];
    }),
  );
}
const vars = readVariables(resolve(workerDirectory, ".dev.vars"));
const botVars = readVariables(resolve(workerDirectory, ".local-bot.env"));

function requireValue(name, minimumLength = 1) {
  const value = vars[name]?.trim();
  if (!value || value.startsWith("replace-with-") || value.length < minimumLength) {
    throw new Error(`${name} is not configured in apps/worker/.dev.vars`);
  }
  return value;
}

function validateConfig() {
  const clientId = requireValue("DISCORD_CLIENT_ID");
  if (!/^\d{17,20}$/u.test(clientId)) throw new Error("DISCORD_CLIENT_ID must be a Discord application ID");
  requireValue("DISCORD_CLIENT_SECRET", 16);
  const key = requireValue("SESSION_ENCRYPTION_KEY", 40);
  const decodedKey = Buffer.from(key, "base64url");
  if (decodedKey.length !== 32 || decodedKey.toString("base64url") !== key) {
    throw new Error("SESSION_ENCRYPTION_KEY must be canonical 32-byte base64url");
  }
  const internalToken = requireValue("INTERNAL_BOT_TOKEN", 32);
  const botToken = botVars.LOCAL_DISCORD_BOT_TOKEN?.trim();
  if (!botToken || botToken.startsWith("replace-with-") || botToken.length < 32) {
    throw new Error("LOCAL_DISCORD_BOT_TOKEN is not configured in apps/worker/.local-bot.env");
  }
  if (vars.ENVIRONMENT !== "local") throw new Error("ENVIRONMENT must be local in apps/worker/.dev.vars");
  if (vars.DISCORD_REDIRECT_URI !== "http://localhost:8787/api/auth/discord/callback") {
    throw new Error("DISCORD_REDIRECT_URI must match the local Discord Developer Portal callback");
  }
  if (botToken === process.env.DISCORD_TOKEN) {
    throw new Error("LOCAL_DISCORD_BOT_TOKEN matches ambient DISCORD_TOKEN; use a dedicated development Bot");
  }
  if (internalToken === process.env.WOTOHA_CLOUDFLARE_BOT_TOKEN) {
    throw new Error("INTERNAL_BOT_TOKEN matches ambient production bridge credentials");
  }
  return { botToken, internalToken };
}

const { botToken, internalToken } = validateConfig();
const workerUrl = "http://127.0.0.1:8787";
const workerResponse = await fetch(`${workerUrl}/api/me`);
if (workerResponse.status !== 401) {
  throw new Error(`local Workers is not ready at ${workerUrl} (expected unauthenticated HTTP 401)`);
}

if (process.argv.includes("--check")) {
  console.log(JSON.stringify({
    oauth: "configured",
    dedicated_bot_token: "configured",
    local_workers: workerUrl,
    bot_data: localDataDirectory,
    outbox_acknowledgement: false,
  }));
  process.exit(0);
}

const cargoCandidates = [
  process.env.CARGO,
  join(homedir(), ".cargo/bin/cargo"),
  "/usr/bin/cargo",
].filter(Boolean);
let cargoPath;
for (const candidate of cargoCandidates) {
  try {
    accessSync(candidate, constants.X_OK);
    cargoPath = candidate;
    break;
  } catch { /* try the next known Cargo location */ }
}
if (!cargoPath) throw new Error("Cargo was not found; set CARGO to the Rust toolchain executable");

console.log("Starting the dedicated development Bot against local Workers; no production credentials are used.");
const botEnvironment = {
  ...process.env,
  DISCORD_TOKEN: botToken,
  WOTOHA_CLOUDFLARE_URL: workerUrl,
  WOTOHA_CLOUDFLARE_BOT_TOKEN: internalToken,
  WOTOHA_CLOUDFLARE_SYNC_TARGET: "local-dev",
  WOTOHA_CLOUDFLARE_ACK_OUTBOX: "false",
  WOTOHA_DATA_DIR: localDataDirectory,
  WOTOHA_RECONNECT_STATE_FILE: join(localDataDirectory, "reconnect.json"),
  WOTOHA_ANALYSIS_CACHE_DIR: join(localDataDirectory, "analysis-cache"),
  WOTOHA_LOG_DIR: join(localDataDirectory, "logs"),
};

if (!botEnvironment.OPUS_LIB_DIR && !botEnvironment.LIBOPUS_LIB_DIR && process.platform === "linux") {
  const architecture = process.arch === "x64" ? "x86_64" : process.arch === "arm64" ? "aarch64" : null;
  const systemOpusLibraryDirectories = architecture
    ? [`/usr/lib/${architecture}-linux-gnu`, `/lib/${architecture}-linux-gnu`, "/usr/local/lib"]
    : [];
  const systemOpusLibraryDirectory = systemOpusLibraryDirectories.find((directory) => existsSync(join(directory, "libopus.a")));
  if (systemOpusLibraryDirectory) {
    const opusPrefix = resolve(workerDirectory, ".wrangler/native-libs/opus");
    const libraryLink = join(opusPrefix, "lib");
    mkdirSync(opusPrefix, { recursive: true });
    try {
      if (!lstatSync(libraryLink).isSymbolicLink() || readlinkSync(libraryLink) !== systemOpusLibraryDirectory) {
        throw new Error("local Opus library path already exists and is not the expected symlink");
      }
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      symlinkSync(systemOpusLibraryDirectory, libraryLink, "dir");
    }
    botEnvironment.OPUS_LIB_DIR = opusPrefix;
  }
}

const child = spawn(cargoPath, ["run", "--locked", "-p", "wotoha-app", "--bin", "wotoha-app"], {
  cwd: repositoryDirectory,
  stdio: "inherit",
  env: botEnvironment,
});

for (const signal of ["SIGINT", "SIGTERM"]) {
  process.once(signal, () => child.kill(signal));
}
child.once("error", (error) => {
  console.error(`could not start Cargo: ${error.message}`);
  process.exitCode = 1;
});
child.once("exit", (code, signal) => {
  if (signal) process.kill(process.pid, signal);
  else process.exitCode = code ?? 1;
});
