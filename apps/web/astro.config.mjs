import { defineConfig } from "astro/config";
import solid from "@astrojs/solid-js";
import { loadEnv } from "vite";

const env = loadEnv(process.env.NODE_ENV ?? "development", process.cwd(), "WOTOHA_");
const localApiTarget =
  process.env.WOTOHA_LOCAL_API_TARGET ??
  env.WOTOHA_LOCAL_API_TARGET ??
  "http://127.0.0.1:8787";
const apiProxy = {
  "/api": {
    target: localApiTarget,
    changeOrigin: true,
    ws: true,
  },
};

export default defineConfig({
  integrations: [solid()],
  site: "https://wotoha.ncamoq.com",
  output: "static",
  vite: {
    server: { proxy: apiProxy },
    preview: { proxy: apiProxy },
  },
});
