interface ShowcaseProps {
    art: string
    alt: string
    className: string
    isFirst?: boolean | undefined
}

export function Showcase({ art, alt, className, isFirst = false }: ShowcaseProps) {
    return (
        <img
            src={art}
            alt={alt}
            width={2176}
            height={1000}
            fetchPriority={isFirst ? "high" : "auto"}
            loading={isFirst ? "eager" : "lazy"}
            className={`w-full rounded-xl object-cover max-sm:aspect-square ${className}`}
        />
    )
}
