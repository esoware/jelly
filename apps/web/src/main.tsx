import { RouterProvider, createBrowserHistory } from "@tanstack/react-router"
import { StrictMode } from "react"
import { createRoot, hydrateRoot } from "react-dom/client"

import { makeRouter } from "@/router.tsx"

const container = document.querySelector("#root")
if (container === null) {
    throw new Error("index.html has no #root element.")
}
const isPrerendered = container.firstElementChild !== null

const router = makeRouter(createBrowserHistory())
if (isPrerendered) {
    router.ssr = { manifest: undefined }
    router.options.scrollRestoration = () => window.scrollY === 0
}

let isFirstRender = true
router.subscribe("onRendered", ({ fromLocation, toLocation }) => {
    if (isFirstRender) {
        isFirstRender = false
        router.options.scrollRestoration = true
        return
    }
    if (fromLocation?.state.key !== toLocation.state.key) {
        return
    }
    if (toLocation.hash === "") {
        window.scrollTo({ top: 0 })
    } else {
        document.querySelector(`#${CSS.escape(toLocation.hash)}`)?.scrollIntoView()
    }
})

await router.load()

const tree = (
    <StrictMode>
        <RouterProvider router={router} />
    </StrictMode>
)

if (isPrerendered) {
    hydrateRoot(container, tree)
} else {
    createRoot(container).render(tree)
}
