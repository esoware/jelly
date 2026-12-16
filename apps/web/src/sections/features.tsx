import holdingsArt from "@/assets/holdings.avif"
import keysArt from "@/assets/keys.avif"
import reviewArt from "@/assets/review.avif"
import { Showcase } from "@/ui/showcase.tsx"

const FEATURES = [
    {
        title: "Your keys stay on your computer",
        description:
            "They are encrypted with your password and never sent anywhere. Jelly locks itself when you step away.",
        art: keysArt,
        alt: "The unlock screen over a blurred recovery phrase",
        className: "object-[53%_50%]",
    },
    {
        title: "All your coins in one place",
        description:
            "See every balance and what it is worth in one window. Jelly only shows tokens it knows, so you will not see spam.",
        art: holdingsArt,
        alt: "Balances and values of sixteen coins",
        className: "object-[45%_50%]",
    },
    {
        title: "Check a payment before you send it",
        description:
            "You see the amount, the full address, and the fee before you enter your password. On most networks you can also choose the fee.",
        art: reviewArt,
        alt: "Jelly's send form, with the review step in front of it",
        className: "object-[82%_50%]",
    },
] as const

const DETAILS = [
    {
        title: "No account, no tracking",
        description:
            "There is nothing to sign up for, and Jelly does not collect any data about you.",
    },
    {
        title: "Your own node",
        description:
            "Jelly works with public nodes out of the box. You can add your own, or connect through a proxy.",
    },
    {
        title: "Open source",
        description: "Jelly's code is on GitHub under the MIT license.",
    },
] as const

export function Features() {
    return (
        <section className="page-gutter mt-20 space-y-16">
            {FEATURES.map((feature) => (
                <article key={feature.title} className="space-y-6">
                    <div className="grid items-end gap-x-12 gap-y-2 md:grid-cols-2">
                        <h2 className="text-headline">{feature.title}</h2>
                        <p className="text-lead text-fg-muted">{feature.description}</p>
                    </div>
                    <Showcase art={feature.art} alt={feature.alt} className={feature.className} />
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
