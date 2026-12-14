import { defineConfig } from "astro/config";
import solid from "@astrojs/solid-js";

const localApiTarget = process.env.WOTOHA_LOCAL_API_TARGET ?? "http://127.0.0.1:8787";
const apiProxy = {
  "/api": {
    target: localApiTarget,
    changeOrigin: false,
    ws: true,
  },
};

export default defineConfig({
  integrations: [solid()],
  output: "static",
  vite: {
    server: { proxy: apiProxy },
    preview: { proxy: apiProxy },
  },
});
