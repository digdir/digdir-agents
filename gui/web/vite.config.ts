import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";

// `npm run dev` serves the page with hot reload and sends the API to a server started with
// `--port 7878 --dev-origin http://localhost:5173`, or at AGENT_GUI_API.
const api = process.env.AGENT_GUI_API ?? "http://127.0.0.1:7878";

export default defineConfig({
  plugins: [react()],
  // xterm.js is most of the bundle, and the page loads from this machine.
  build: { chunkSizeWarningLimit: 1024 },
  server: {
    port: 5173,
    strictPort: true,
    // The server checks Host, so the proxy sends the server's own. It keeps the page's Origin, which the server
    // trusts only when started with --dev-origin.
    proxy: { "/api": { target: api, changeOrigin: true, ws: true } },
  },
  test: { environment: "jsdom" },
});
