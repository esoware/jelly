import { Spinner } from "@/ui/spinner.tsx"

export function Splash() {
    return (
        <div className="flex h-full items-center justify-center gap-2 text-body text-fg-muted">
            <Spinner />
            Opening Jelly...
        </div>
    )
}
