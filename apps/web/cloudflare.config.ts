import { defineConfig } from "cf/config"

export default defineConfig({
    worker: {
        name: "jelly-web",
        compatibilityDate: "2026-12-16",
        domains: ["jelly.cash"],
        assets: { notFoundHandling: "404-page" },
    },
})
