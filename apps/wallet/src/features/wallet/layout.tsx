import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { Outlet, useMatch, useNavigate, useParams } from "@tanstack/react-router"
import { useState } from "react"
import type { ComponentProps, ReactNode } from "react"

import { AllocationMark } from "@/features/wallet/donut.tsx"
import type { AssetId, ChainId } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { chainName, withShownAsset } from "@/lib/chain.ts"
import { appendClassName } from "@/lib/class-name.ts"
import { describeStaleChain } from "@/lib/failure.ts"
import { allocate } from "@/lib/portfolio.ts"
import { chainQueries } from "@/query/chain.ts"
import { useHoldings } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { useSettingMutation } from "@/query/setting.ts"
import { usePrices } from "@/store.ts"
import { accentStyle } from "@/ui/accent-style.ts"
import { Carousel } from "@/ui/carousel.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Panel } from "@/ui/panel.tsx"
import { SegmentedGroup, SegmentedList, SegmentedTab, SegmentedTabs } from "@/ui/segmented.tsx"
import { Skeleton } from "@/ui/skeleton.tsx"
import { StepTransition } from "@/ui/step-transition.tsx"
import { notify } from "@/ui/toast.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { CHAIN_BRANDS, ChainLogo } from "@/widgets/logos.tsx"

const PORTFOLIO = "portfolio"

const CONTACTS = "contacts"

type WalletView = ChainId | typeof PORTFOLIO | typeof CONTACTS

function walletViews(chains: readonly ChainId[]): WalletView[] {
    return [PORTFOLIO, CONTACTS, ...chains]
}

export function useSetShownAsset() {
    return useSettingMutation<AssetId>({
        mutationFn: ipc.setShownAsset,
        patch: (next, settings) => ({ shownTokens: withShownAsset(settings.shownTokens, next) }),
        errorTitle: "Could not switch the asset",
    })
}

export function HeroPanel({ className, ...props }: ComponentProps<"section">) {
    return (
        <Panel
            className={appendClassName("shrink-0 gap-4 bg-accent-surface p-4", className)}
            {...props}
        />
    )
}

interface StaleMarkProps {
    chain: ChainId
}

export function StaleMark({ chain }: StaleMarkProps) {
    const stale = useQuery(chainQueries.stale()).data?.find((entry) => entry.chain === chain)
    if (stale === undefined) {
        return null
    }
    return (
        <TooltipText
            content={`Not up to date. ${describeStaleChain(stale)}`}
            render={<span className="flex shrink-0 self-center text-warn" />}
        >
            <Icon name="warning" className="size-icon-sm" />
        </TooltipText>
    )
}

interface HeroLogoProps {
    chain: ChainId | null
    children: ReactNode
}

export function HeroLogo({ chain, children }: HeroLogoProps) {
    const [isSpinning, setIsSpinning] = useState(false)
    const sync = useIpcMutation<ChainId[], ChainId | null>({
        mutationFn: ipc.syncNow,
        errorTitle: "Could not start a sync",
        onDone: (chains) => {
            if (chains.length === 0) {
                notify.warning("No chain to sync")
            }
        },
    })

    return (
        <TooltipText
            content="Sync now"
            render={
                <button
                    type="button"
                    data-spinning={isSpinning}
                    className="group/logo relative flex shrink-0 rounded-full"
                    onClick={() => {
                        if (!isSpinning) {
                            setIsSpinning(true)
                            sync.mutate(chain)
                        }
                    }}
                />
            }
        >
            {children}
            <span className="absolute inset-0 flex items-center justify-center rounded-full bg-logo-cover text-fg opacity-0 transition-opacity duration-base ease-standard group-hover/logo:opacity-100 group-focus-visible/logo:opacity-100 group-data-[spinning=true]/logo:opacity-100">
                <Icon
                    name="sync"
                    className="size-icon-lg group-data-[spinning=true]/logo:animate-spin"
                    onAnimationIteration={() => {
                        if (!sync.isPending) {
                            setIsSpinning(false)
                        }
                    }}
                />
            </span>
        </TooltipText>
    )
}

interface HeroPanelTopProps {
    children: ReactNode
}

export function HeroPanelTop({ children }: HeroPanelTopProps) {
    return <div className="flex h-9 items-center gap-3">{children}</div>
}

interface HeroPanelFiguresProps {
    children: ReactNode
}

export function HeroPanelFigures({ children }: HeroPanelFiguresProps) {
    return <div className="flex flex-col gap-1">{children}</div>
}

interface HeroFigureProps {
    isLong: boolean
    children: ReactNode
}

export function HeroFigure({ isLong, children }: HeroFigureProps) {
    return (
        <span
            data-long={isLong}
            className="text-display tabular-nums data-[long=true]:text-headline"
        >
            {children}
        </span>
    )
}

function PortfolioMark() {
    return <AllocationMark allocation={allocate(useHoldings(), usePrices())} />
}

interface WalletNavProps {
    chains: readonly ChainId[]
    view: WalletView
}

function WalletNav({ chains, view }: WalletNavProps) {
    const navigate = useNavigate()

    return (
        <SegmentedTabs
            value={view}
            onValueChange={(next) => {
                if (next === PORTFOLIO) {
                    void navigate({ to: "/wallet/portfolio" })
                } else if (next === CONTACTS) {
                    void navigate({ to: "/wallet/contacts" })
                } else {
                    void navigate({ to: "/wallet/$chain", params: { chain: next } })
                }
            }}
        >
            <SegmentedList className="flex min-w-0 shrink-0 items-center gap-3">
                <SegmentedGroup variant="accent">
                    <SegmentedTab
                        item={{
                            value: PORTFOLIO,
                            label: "Portfolio",
                            icon: <PortfolioMark />,
                        }}
                    />
                    <SegmentedTab
                        item={{
                            value: CONTACTS,
                            label: "Address book",
                            icon: <Icon name="contacts" className="size-icon-lg" />,
                        }}
                    />
                </SegmentedGroup>
                <Carousel activeKey={view} className="flex-1 px-2">
                    {chains.map((chain) => (
                        <SegmentedTab
                            key={chain}
                            item={{
                                value: chain,
                                label: chainName(chain),
                                icon: <ChainLogo chain={chain} />,
                            }}
                        />
                    ))}
                </Carousel>
            </SegmentedList>
        </SegmentedTabs>
    )
}

export function WalletLayout() {
    const { chain } = useParams({ strict: false })
    const contactsMatch = useMatch({ from: "/_unlocked/wallet/contacts", shouldThrow: false })
    const view: WalletView = chain ?? (contactsMatch === undefined ? PORTFOLIO : CONTACTS)
    const chains = useSuspenseQuery(chainQueries.enabled()).data

    return (
        <div className="flex h-full flex-col gap-3 px-3 pt-1 pb-3">
            <div
                style={chain === undefined ? undefined : accentStyle(CHAIN_BRANDS[chain].color)}
                className="transition-[--color-accent] duration-base ease-enter"
            >
                <WalletNav chains={chains} view={view} />
            </div>
            <StepTransition
                step={walletViews(chains).indexOf(view)}
                className="flex min-h-0 flex-1 gap-3"
            >
                <Outlet />
            </StepTransition>
        </div>
    )
}

export function WalletLayoutFallback() {
    return (
        <div className="flex flex-col gap-3 px-3 pt-1 pb-3">
            <Skeleton className="h-11 w-64" />
            <Skeleton className="h-9 w-full" />
            <Skeleton className="h-9 w-full" />
        </div>
    )
}
