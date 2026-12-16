import { IconGithub } from "@jelly/icons"

import walletArt from "@/assets/wallet.avif"
import { NEW_TAB, REPOSITORY_URL } from "@/lib/site.ts"
import { DownloadButton } from "@/sections/download-button.tsx"
import { LinkButton } from "@/ui/link-button.tsx"
import { Showcase } from "@/ui/showcase.tsx"

export function Hero() {
    return (
        <section className="page-gutter">
            <div className="space-y-5 pt-12 pb-10">
                <div className="space-y-2.5">
                    <h1 className="text-display">A crypto wallet for your desktop</h1>
                    <p className="max-w-prose text-lead text-pretty text-fg-muted">
                        Send, receive, and keep track of your coins in one app. Jelly is free, open
                        source and doesn&apos;t need an account.
                    </p>
                </div>
                <div className="flex flex-wrap gap-2">
                    <DownloadButton />
                    <LinkButton href={REPOSITORY_URL} {...NEW_TAB} variant="secondary">
                        <IconGithub />
                        GitHub
                    </LinkButton>
                </div>
            </div>
            <Showcase
                art={walletArt}
                alt="Jelly's portfolio, with a receive address and an incoming payment"
                className="object-[3%_50%]"
                isFirst
            />
        </section>
    )
}
