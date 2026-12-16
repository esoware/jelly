import logoUrl from "@jelly/branding/logo.svg"
import { IconArrowDownToLine, IconSquareArrowTopRight } from "@jelly/icons"
import { Link } from "@tanstack/react-router"

import { NEW_TAB, REPOSITORY_URL } from "@/lib/site.ts"
import { RouteButton } from "@/ui/link-button.tsx"

const NAV_LINK_CLASSES =
    "inline-flex items-center gap-1.5 rounded-full px-3 py-1.5 font-medium text-fg-muted transition-colors hover:text-fg"

export function Header() {
    return (
        <header className="header-veil sticky top-0 z-20">
            <div className="page-gutter flex h-15 items-center justify-between sm:grid sm:grid-cols-[1fr_auto_1fr]">
                <Link to="/" className="justify-self-start">
                    <img src={logoUrl} alt="Jelly" className="size-6 not-dark:invert" />
                </Link>
                <nav className="flex max-sm:hidden">
                    <Link to="/" hash="questions" className={NAV_LINK_CLASSES}>
                        Questions
                    </Link>
                    <a href={REPOSITORY_URL} {...NEW_TAB} className={NAV_LINK_CLASSES}>
                        GitHub
                        <IconSquareArrowTopRight className="size-3.5" />
                    </a>
                </nav>
                <div className="flex justify-self-end">
                    <RouteButton to="/download/">
                        <IconArrowDownToLine />
                        Download
                    </RouteButton>
                </div>
            </div>
        </header>
    )
}
