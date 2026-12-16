import closingArt from "@/assets/closing.avif"
import { DownloadButton } from "@/sections/download-button.tsx"
import { Banner } from "@/ui/banner.tsx"

export function Closing() {
    return (
        <section className="page-gutter mt-20">
            <Banner art={closingArt} align="center">
                <h2 className="text-display">Get Jelly</h2>
                <p className="mt-1.5 mb-5 text-lead">Jelly is free on Windows, macOS, and Linux.</p>
                <DownloadButton variant="inverted" />
            </Banner>
        </section>
    )
}
