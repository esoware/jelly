import tailwindcss from "@tailwindcss/vite"
import react from "@vitejs/plugin-react"
import { defineConfig } from "vite-plus"

export default defineConfig({
    plugins: [
        react({ compiler: true, exclude: [/\/node_modules\//u, "**/*.gen.tsx"] }),
        tailwindcss({ optimize: false }),
    ],
    resolve: { tsconfigPaths: true },
    server: { port: 1430, strictPort: true },
    build: {
        modulePreload: { polyfill: false },
        assetsInlineLimit: 0,
        license: { fileName: "licenses.md" },
    },
    run: {
        tasks: {
            dev: { command: "vp dev", cache: false },
            preview: { command: "vp preview", cache: false },
            build: {
                command:
                    "vp build && vp build --ssr src/prerender.tsx --outDir dist/server && node dist/server/prerender.js",
            },
        },
    },
})
