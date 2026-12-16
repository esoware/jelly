import {
    Outlet,
    createRootRoute,
    createRoute,
    createRouter,
    useMatches,
} from "@tanstack/react-router"
import type { RouterHistory } from "@tanstack/react-router"

import { DOWNLOAD, HOME } from "@/lib/pages.ts"
import type { Page } from "@/lib/pages.ts"
import { DownloadPage } from "@/pages/download.tsx"
import { HomePage } from "@/pages/home.tsx"
import { NotFoundPage } from "@/pages/not-found.tsx"
import { Footer } from "@/sections/footer.tsx"
import { Header } from "@/sections/header.tsx"
import { PageHead } from "@/ui/page-head.tsx"
import { Rings } from "@/ui/rings.tsx"

declare module "@tanstack/react-router" {
    interface Register {
        router: ReturnType<typeof makeRouter>
    }

    interface StaticDataRouteOption {
        page?: Page
    }
}

function Layout() {
    const page = useMatches({ select: (matches) => matches.at(-1)?.staticData.page })

    return (
        <>
            {page === undefined ? null : <PageHead page={page} />}
            <Header />
            <main className="relative -mt-15 pt-15">
                <div className="absolute inset-x-0 top-0 -z-10 h-120">
                    <Rings />
                </div>
                <Outlet />
            </main>
            <Footer />
        </>
    )
}

const rootRoute = createRootRoute({ component: Layout, notFoundComponent: NotFoundPage })

const homeRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: HOME.path,
    staticData: { page: HOME },
    component: HomePage,
})

const downloadRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: DOWNLOAD.path,
    staticData: { page: DOWNLOAD },
    component: DownloadPage,
})

const routeTree = rootRoute.addChildren([homeRoute, downloadRoute])

export function makeRouter(history: RouterHistory) {
    return createRouter({
        routeTree,
        history,
        trailingSlash: "always",
        scrollRestoration: !import.meta.env.SSR,
        scrollRestorationBehavior: "instant",
    })
}
