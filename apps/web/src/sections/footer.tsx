import logoUrl from "@jelly/branding/logo.svg"
import { Link } from "@tanstack/react-router"

import { ISSUES_URL, LICENSE_URL, NEW_TAB, RELEASES_URL, REPOSITORY_URL } from "@/lib/site.ts"
import { Rings } from "@/ui/rings.tsx"

const EXTERNAL_LINKS = [
    { label: "Release notes", url: RELEASES_URL },
    { label: "Source code", url: REPOSITORY_URL },
    { label: "Report a problem", url: ISSUES_URL },
    { label: "MIT license", url: LICENSE_URL },
] as const

const LINK_CLASSES = "text-fg-muted transition-colors hover:text-fg"

export function Footer() {
    return (
        <footer className="relative isolate mt-auto pt-44 pb-8">
            <div className="absolute inset-0 -z-10 -scale-y-100 opacity-50">
                <Rings />
            </div>
            <div className="page-gutter flex flex-wrap items-center justify-between gap-x-10 gap-y-6">
                <img src={logoUrl} alt="Jelly" className="size-6 not-dark:invert" />
                <nav className="flex flex-wrap gap-x-7 gap-y-3 text-caption">
                    <Link to="/download/" className={LINK_CLASSES}>
                        Download
                    </Link>
                    {EXTERNAL_LINKS.map((link) => (
                        <a key={link.label} href={link.url} {...NEW_TAB} className={LINK_CLASSES}>
                            {link.label}
                        </a>
                    ))}
                </nav>
            </div>
        </footer>
    )
}
