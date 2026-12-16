import { RouteButton } from "@/ui/link-button.tsx"

export function NotFoundPage() {
    return (
        <div className="absolute inset-x-0 top-[50dvh] z-10 page-gutter -translate-y-1/2">
            <title>Jelly Wallet - Page not found</title>
            <section className="flex flex-col items-center rounded-xl bg-surface px-6 py-14 text-center">
                <h1 className="text-display">Page not found</h1>
                <p className="mt-1.5 mb-5 text-lead text-fg-muted">
                    There is no page at this address.
                </p>
                <RouteButton to="/">Back to home</RouteButton>
            </section>
        </div>
    )
}
