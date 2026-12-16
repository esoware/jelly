import { IconPlusMedium } from "@jelly/icons"

const QUESTIONS = [
    {
        question: "Is it free?",
        answer: "Yes. Jelly adds no fees of its own. You only pay the network fee when you send.",
    },
    {
        question: "Can I use a wallet I already have?",
        answer: "Yes. Restore it from a seed phrase of 12 to 24 words, or import a private key. Monero keys and 25-word Monero seeds cannot be imported.",
    },
    {
        question: "What if I lose my computer?",
        answer: "Install Jelly on another one and restore your wallet from its seed phrase. Private keys you imported are not part of the seed phrase, so back those up separately.",
    },
    {
        question: "What if I forget my password?",
        answer: "It cannot be reset. Make sure you have your seed phrase, and your passphrase if you use one, then delete the wallet and restore it. Private keys you imported are lost unless you backed them up separately.",
    },
    {
        question: "Does it support hardware wallets?",
        answer: "No.",
    },
    {
        question: "Is there a mobile app?",
        answer: "No. Jelly runs on Windows, macOS, and Linux.",
    },
    {
        question: "How do I update it?",
        answer: "Download the new version and replace the old one. Your wallets are kept.",
    },
] as const

export function Questions() {
    return (
        <section id="questions" className="mx-auto mt-20 max-w-narrow px-5">
            <h2 className="mb-5 text-headline">Questions</h2>
            <div className="border-t border-edge">
                {QUESTIONS.map((entry) => (
                    <details key={entry.question} className="group answer border-b border-edge">
                        <summary className="flex cursor-pointer list-none items-center justify-between gap-6 py-3.5 font-medium transition-colors marker:hidden hover:text-accent-text">
                            {entry.question}
                            <IconPlusMedium className="size-4 shrink-0 text-fg-faint transition-transform duration-base ease-enter group-open:rotate-45" />
                        </summary>
                        <p className="pr-10 pb-4 text-fg-muted">{entry.answer}</p>
                    </details>
                ))}
            </div>
        </section>
    )
}
