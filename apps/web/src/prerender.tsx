import { appendFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { dirname, join } from "node:path"

import fontLicense from "@jelly/branding/fonts/clarity-city-license.txt?raw"
import { RouterProvider, createMemoryHistory } from "@tanstack/react-router"
import { renderToString } from "react-dom/server"

import type { Page } from "@/lib/pages.ts"
import { SITE_URL } from "@/lib/site.ts"
import { makeRouter } from "@/router.tsx"

const IMAGE = {
    "@type": "ImageObject",
    url: `${SITE_URL}/og.jpg`,
    width: 1200,
    height: 630,
}

const DOCUMENT_PATTERN = /<head>(?<head>.*?)<\/head><body>(?<body>.*)<\/body>/su

const serverFolder = import.meta.dirname
const siteFolder = join(serverFolder, "..")
const template = readFileSync(join(siteFolder, "index.html"), "utf8")

function structuredData({ path, title, description }: Page): string {
    const url = `${SITE_URL}${path}`
    return JSON.stringify({
        "@context": "https://schema.org",
        "@type": "WebPage",
        "@id": `${url}#webpage`,
        url,
        name: title,
        isPartOf: { "@id": `${SITE_URL}/#website` },
        description,
        inLanguage: "en",
        primaryImageOfPage: IMAGE,
    })
}

async function renderPage(path: string, fileName: string, metadata = ""): Promise<void> {
    const router = makeRouter(createMemoryHistory({ initialEntries: [path] }))
    await router.load()
    const markup = renderToString(
        <html lang="en">
            <head />
            <body>
                <RouterProvider router={router} />
            </body>
        </html>,
    )
    const { head, body } = DOCUMENT_PATTERN.exec(markup)?.groups ?? {}
    if (head === undefined || body === undefined) {
        throw new Error(`${path} rendered no document.`)
    }
    const file = join(siteFolder, fileName)
    mkdirSync(dirname(file), { recursive: true })
    writeFileSync(
        file,
        template
            .replace("<!--head-->", () => `${head}${metadata}`)
            .replace("<!--page-->", () => body),
    )
}

const { routesByPath } = makeRouter(createMemoryHistory())
const pages = Object.values(routesByPath).map(({ fullPath, options }) => {
    const page = options.staticData?.page
    if (page === undefined) {
        throw new Error(`The route ${fullPath} has no page.`)
    }
    return page
})
await Promise.all([
    ...pages.map((page) =>
        renderPage(
            page.path,
            `${page.path}index.html`,
            `<script type="application/ld+json">${structuredData(page)}</script>`,
        ),
    ),
    renderPage("/404/", "404.html"),
])

appendFileSync(join(siteFolder, "licenses.md"), `\n## Clarity City\n\n${fontLicense}`)

rmSync(serverFolder, { recursive: true })
