import { appendClassName } from "@/lib/class-name.ts"
import { withoutPrefix } from "@/lib/format.ts"
import { TooltipText } from "@/ui/tooltip.tsx"

const TAIL_CHARS = 6

interface MiddleTruncateProps {
    value: string
    hasTooltip?: boolean | undefined
    className?: string | undefined
}

export function MiddleTruncate({ value, hasTooltip = true, className }: MiddleTruncateProps) {
    const shown = withoutPrefix(value)
    const cut = Math.max(0, shown.length - TAIL_CHARS)
    return (
        <TooltipText
            content={hasTooltip ? value : null}
            render={
                <span className={appendClassName("inline-flex max-w-full min-w-0", className)} />
            }
        >
            <span className="truncate">{shown.slice(0, cut)}</span>
            <span className="shrink-0">{shown.slice(cut)}</span>
        </TooltipText>
    )
}
