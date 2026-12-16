import holdingsArt from "@/assets/holdings.avif"
import keysArt from "@/assets/keys.avif"
import reviewArt from "@/assets/review.avif"
import { Showcase } from "@/ui/showcase.tsx"

const FEATURES = [
    {
        title: "Start a new wallet or bring your own",
        description:
            "Create a seed phrase or type in the one you already have, and it stays encrypted on your computer.",
        art: keysArt,
        alt: "The unlock screen over a blurred recovery phrase",
        className: "object-[53%_50%]",
    },
    {
        title: "Bitcoin, Ethereum, Solana, Monero, and more",
        description:
            "Keep them all in one wallet, stablecoins included, and see what everything is worth.",
        art: holdingsArt,
        alt: "Balances and values of sixteen coins",
        className: "object-[45%_50%]",
    },
    {
        title: "Know the fee before you send",
        description:
            "Paste an address, enter an amount, and check what it costs before anything leaves your wallet.",
        art: reviewArt,
        alt: "Jelly's send form, with the review step in front of it",
        className: "object-[82%_50%]",
    },
] as const

const DETAILS = [
    {
        title: "No tracking",
        description: "Jelly doesn't collect anything about you or your coins.",
    },
    {
        title: "Your own node",
        description: "Use the public nodes Jelly comes with, or connect it to yours.",
    },
    {
        title: "Open source",
        description: "All of the code is on GitHub under the MIT license.",
    },
] as const

export function Features() {
    return (
        <section className="page-gutter mt-20 space-y-16">
            {FEATURES.map((feature) => (
                <article
                    key={feature.title}
                    className="flex flex-col gap-x-10 gap-y-6 md:flex-row md:items-center md:odd:flex-row-reverse"
                >
                    <div className="space-y-2.5 md:flex-1">
                        <h2 className="text-headline">{feature.title}</h2>
                        <p className="text-lead text-fg-muted">{feature.description}</p>
                    </div>
                    <Showcase
                        art={feature.art}
                        alt={feature.alt}
                        className={`md:w-7/10 ${feature.className}`}
                    />
                </article>
            ))}
            <dl className="grid gap-x-10 gap-y-6 border-t border-edge pt-10 md:grid-cols-3">
                {DETAILS.map((detail) => (
                    <div key={detail.title} className="space-y-1">
                        <dt className="text-title">{detail.title}</dt>
                        <dd className="text-fg-muted">{detail.description}</dd>
                    </div>
                ))}
            </dl>
        </section>
    )
}
