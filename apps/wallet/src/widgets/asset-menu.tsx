import type { ReactElement, ReactNode } from "react"

import type { Amount, AssetId } from "@/ipc/bindings.gen.ts"
import { assetFromKey, assetKey, assetName, groupAssets } from "@/lib/chain.ts"
import {
    Menu,
    MenuGroup,
    MenuPopup,
    MenuRadioGroup,
    MenuRadioItem,
    MenuTrigger,
} from "@/ui/menu.tsx"
import { CryptoAmount } from "@/widgets/amounts.tsx"
import { AssetLogo } from "@/widgets/logos.tsx"

interface AssetMenuProps {
    assets: readonly AssetId[]
    asset: AssetId
    onAssetChange: (asset: AssetId) => void
    onOpenChange?: ((isOpen: boolean) => void) | undefined
    amountFor: (asset: AssetId) => Amount | bigint | null
    manage?: ReactNode
    trigger: ReactElement
}

export function AssetMenu({
    assets,
    asset,
    onAssetChange,
    onOpenChange,
    amountFor,
    manage,
    trigger,
}: AssetMenuProps) {
    function pick(key: string): void {
        const next = assetFromKey(key)
        if (next !== null) {
            onAssetChange(next)
        }
    }

    return (
        <Menu onOpenChange={onOpenChange}>
            <MenuTrigger render={trigger} />
            <MenuPopup align="end" className="min-w-60">
                {groupAssets(assets).map((group) => (
                    <MenuRadioGroup
                        key={group.label ?? "native"}
                        label={group.label}
                        value={assetKey(asset)}
                        onValueChange={pick}
                    >
                        {group.assets.map((option) => (
                            <MenuRadioItem
                                key={assetKey(option)}
                                value={assetKey(option)}
                                description={
                                    <CryptoAmount
                                        amount={amountFor(option)}
                                        asset={option}
                                        isCompact
                                    />
                                }
                            >
                                <AssetLogo asset={option} />
                                <span className="min-w-0 truncate">{assetName(option)}</span>
                            </MenuRadioItem>
                        ))}
                    </MenuRadioGroup>
                ))}
                {manage === undefined ? null : <MenuGroup>{manage}</MenuGroup>}
            </MenuPopup>
        </Menu>
    )
}
