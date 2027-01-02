import { useSuspenseQuery } from "@tanstack/react-query"
import { useParams } from "@tanstack/react-router"
import { useState } from "react"

import { ActivityPanel } from "@/features/wallet/activity.tsx"
import { AddressesPanel } from "@/features/wallet/addresses.tsx"
import {
    HeroFigure,
    HeroLogo,
    HeroPanel,
    HeroPanelFigures,
    HeroPanelTop,
    StaleMark,
    useSetShownAsset,
} from "@/features/wallet/layout.tsx"
import { CHART_RANGES } from "@/features/wallet/price-scale.ts"
import type { ChartRange } from "@/features/wallet/price-scale.ts"
import { PricePanel } from "@/features/wallet/price.tsx"
import { ReceiveDialog } from "@/features/wallet/receive.tsx"
import { SendDialog } from "@/features/wallet/send.tsx"
import { TokenMenu } from "@/features/wallet/token-menu.tsx"
import type { AssetId, HeldAmount } from "@/ipc/bindings.gen.ts"
import { ZERO_AMOUNT, formatAmount, formatAmountCompact } from "@/lib/amount.ts"
import {
    assetDecimals,
    assetName,
    assetSymbol,
    chainMeta,
    chainName,
    customToken,
    shownAsset,
} from "@/lib/chain.ts"
import { HELD_LABELS, HELD_TITLES, positionOf } from "@/lib/portfolio.ts"
import type { Holdings } from "@/lib/portfolio.ts"
import { useHasUnreadBalances, useHoldings, usePriceChartPrefetch } from "@/query/money.ts"
import { settingQueries } from "@/query/setting.ts"
import { useVisibleAssets } from "@/query/token.ts"
import { accentStyle } from "@/ui/accent-style.ts"
import { Button } from "@/ui/button.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Spinner } from "@/ui/spinner.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { CryptoAmount, FiatAmount } from "@/widgets/amounts.tsx"
import { AssetMenu } from "@/widgets/asset-menu.tsx"
import { AssetLogo, ChainLogo, assetColors } from "@/widgets/logos.tsx"

const LONG_FIGURE_CHARS = 11

interface HeldMarkProps {
    held: readonly HeldAmount[]
    asset: AssetId
}

function HeldMark({ held, asset }: HeldMarkProps) {
    const [first, second] = held
    if (first === undefined) {
        return null
    }
    const title = second === undefined ? HELD_TITLES[first.reason] : "On hold"
    const total = held.reduce((sum, entry) => sum + BigInt(entry.amount), ZERO_AMOUNT)

    return (
        <TooltipText
            side="right"
            content={held.map((entry) => (
                <p key={entry.reason}>
                    <CryptoAmount amount={entry.amount} asset={asset} />
                    {` ${HELD_LABELS[entry.reason]}`}
                </p>
            ))}
            render={
                <span className="min-w-0 animate-fade-in truncate rounded-full bg-surface px-2 text-caption text-fg-muted tabular-nums" />
            }
        >
            {`${title} ${formatAmountCompact(total, assetDecimals(asset))} ${assetSymbol(asset)}`}
        </TooltipText>
    )
}

interface BalancePanelProps {
    holdings: Holdings
    asset: AssetId
    assets: readonly AssetId[]
    onAssetChange: (asset: AssetId) => void
    onAssetMenuOpenChange: (isOpen: boolean) => void
    onSend: () => void
    onReceive: () => void
}

function BalancePanel({
    holdings,
    asset,
    assets,
    onAssetChange,
    onAssetMenuOpenChange,
    onSend,
    onReceive,
}: BalancePanelProps) {
    const { chain } = holdings
    const position = positionOf(holdings, asset)
    const amount = holdings.isUnread ? null : position.amount
    const text = formatAmount(amount, assetDecimals(asset))
    const hasUnread = useHasUnreadBalances(true, chain)

    return (
        <HeroPanel style={accentStyle(assetColors(asset).color)} className="transition-colors">
            <HeroPanelTop>
                <HeroLogo chain={chain}>
                    <AssetLogo asset={asset} className="size-8" />
                </HeroLogo>
                <div className="flex min-w-0 flex-1 flex-col">
                    <span className="truncate text-title">{assetName(asset)}</span>
                    <span className="flex min-w-0 items-center gap-1 text-caption text-fg-muted">
                        On
                        <ChainLogo chain={chain} className="size-icon-sm" />
                        <span className="truncate">{chainName(chain)}</span>
                    </span>
                </div>
                {chainMeta(chain).hasTokens ? (
                    <AssetMenu
                        assets={assets}
                        asset={asset}
                        onAssetChange={onAssetChange}
                        onOpenChange={onAssetMenuOpenChange}
                        amountFor={(option) =>
                            holdings.isUnread ? null : positionOf(holdings, option).amount
                        }
                        manage={<TokenMenu chain={chain} />}
                        trigger={
                            <Button variant="ghost" size="icon-sm">
                                <Icon name="switch" />
                            </Button>
                        }
                    />
                ) : null}
            </HeroPanelTop>

            <HeroPanelFigures>
                <p className="flex min-w-0 items-baseline gap-2">
                    <HeroFigure isLong={text.length > LONG_FIGURE_CHARS}>{text}</HeroFigure>
                    <span className="text-body text-fg-muted">{assetSymbol(asset)}</span>
                    <StaleMark chain={chain} />
                    {hasUnread ? (
                        <TooltipText
                            content="Some balances have not loaded yet."
                            render={<span className="flex shrink-0 self-center text-fg-faint" />}
                        >
                            <Spinner size="sm" />
                        </TooltipText>
                    ) : null}
                </p>
                <div className="flex h-4 items-center justify-between gap-2">
                    <FiatAmount
                        amount={amount}
                        asset={asset}
                        className="text-body not-data-[stale=true]:text-fg-muted"
                    />
                    <HeldMark held={position.held} asset={asset} />
                </div>
            </HeroPanelFigures>

            <div className="flex gap-2">
                <Button variant="secondary" className="flex-1" onClick={onReceive}>
                    <Icon name="receive" />
                    Receive
                </Button>
                <Button className="flex-1" onClick={onSend}>
                    <Icon name="send" />
                    Send
                </Button>
            </div>
        </HeroPanel>
    )
}

type Action = "send" | "receive" | null

export function ChainView() {
    const { chain } = useParams({ from: "/_unlocked/wallet/$chain" })
    const holdings = useHoldings().find((entry) => entry.chain === chain)
    const settings = useSuspenseQuery(settingQueries.all())
    const [action, setAction] = useState<Action>(null)
    const [range, setRange] = useState<ChartRange>("1d")
    const { mutate: saveShownAsset } = useSetShownAsset()
    const assets = useVisibleAssets(chain)
    const prefetchCharts = usePriceChartPrefetch(chain, assets)

    if (holdings === undefined) {
        return null
    }

    const asset = shownAsset(chain, settings.data.shownTokens, assets)
    const isChartShown =
        settings.data.isPriceFeedEnabled &&
        settings.data.isPriceChartEnabled &&
        customToken(asset) === null

    function handleAssetMenuOpenChange(isMenuOpen: boolean): void {
        if (isMenuOpen && isChartShown) {
            prefetchCharts(CHART_RANGES[range].interval)
        }
    }

    function handleReceive(): void {
        setAction("receive")
    }

    function handleOpenChange(isOpen: boolean): void {
        if (!isOpen) {
            setAction(null)
        }
    }

    return (
        <>
            <div className="flex w-72 shrink-0 flex-col gap-3">
                <BalancePanel
                    holdings={holdings}
                    asset={asset}
                    assets={assets}
                    onAssetChange={saveShownAsset}
                    onAssetMenuOpenChange={handleAssetMenuOpenChange}
                    onSend={() => {
                        setAction("send")
                    }}
                    onReceive={handleReceive}
                />
                <AddressesPanel chain={chain} asset={asset} />
            </div>
            <div className="flex min-w-0 flex-1 flex-col gap-3">
                <ActivityPanel chain={chain} onReceive={handleReceive} />
                {isChartShown ? (
                    <PricePanel asset={asset} range={range} onRangeChange={setRange} />
                ) : null}
            </div>

            <SendDialog
                chain={chain}
                asset={asset}
                open={action === "send"}
                onOpenChange={handleOpenChange}
            />
            <ReceiveDialog
                chain={chain}
                asset={asset}
                open={action === "receive"}
                onOpenChange={handleOpenChange}
            />
        </>
    )
}
