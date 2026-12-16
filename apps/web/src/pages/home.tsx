import { Closing } from "@/sections/closing.tsx"
import { Features } from "@/sections/features.tsx"
import { Hero } from "@/sections/hero.tsx"
import { Questions } from "@/sections/questions.tsx"

export function HomePage() {
    return (
        <>
            <Hero />
            <Features />
            <Questions />
            <Closing />
        </>
    )
}
