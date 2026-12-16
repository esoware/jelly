import { createLink } from "@tanstack/react-router"
import type { ComponentProps } from "react"

export type LinkButtonVariant = "primary" | "secondary" | "inverted"

const VARIANT_CLASSES = {
    primary: "bg-accent text-accent-fg hover:bg-accent-hover",
    secondary: "bg-surface text-fg hover:bg-hover",
    inverted: "bg-accent-fg text-accent-ink hover:bg-accent-fg/90",
} as const satisfies Record<LinkButtonVariant, string>

interface LinkButtonProps extends Omit<ComponentProps<"a">, "className"> {
    variant?: LinkButtonVariant | undefined
}

export function LinkButton({ variant = "primary", ...props }: LinkButtonProps) {
    return (
        <a
            {...props}
            className={`inline-flex h-9 shrink-0 items-center justify-center gap-2 rounded-full px-4 font-semibold whitespace-nowrap transition-colors [&_svg]:size-4 ${VARIANT_CLASSES[variant]}`}
        />
    )
}

export const RouteButton = createLink(LinkButton)
