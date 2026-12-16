import type { ReactNode } from "react"

type BannerAlignment = "center" | "start"

const ALIGNMENT_CLASSES = {
    center: "items-center text-center",
    start: "items-start",
} as const satisfies Record<BannerAlignment, string>

interface BannerProps {
    art: string
    align: BannerAlignment
    isFirst?: boolean | undefined
    children: ReactNode
}

export function Banner({ art, align, isFirst = false, children }: BannerProps) {
    return (
        <div
            className={`relative isolate flex flex-col overflow-hidden rounded-xl bg-accent px-6 py-14 text-accent-fg max-sm:pb-72 sm:h-95 sm:justify-center sm:px-12 ${ALIGNMENT_CLASSES[align]}`}
        >
            <img
                src={art}
                alt=""
                fetchPriority={isFirst ? "high" : "auto"}
                loading={isFirst ? "eager" : "lazy"}
                className={`absolute inset-x-0 bottom-0 -z-10 w-full object-cover max-sm:h-72 max-sm:mask-t-from-88% sm:h-full ${align === "center" ? "max-sm:object-left" : "object-right"}`}
            />
            {children}
        </div>
    )
}
