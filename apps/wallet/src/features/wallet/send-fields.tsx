import { useRef } from "react"

import { ContactPicker } from "@/features/wallet/contacts.tsx"
import type { Payee } from "@/features/wallet/contacts.tsx"
import type { AddressRecord, Amount, AmountEntry, AssetId, ChainId } from "@/ipc/bindings.gen.ts"
import { ZERO_AMOUNT, amountToBigInt, formatAmount } from "@/lib/amount.ts"
import {
    assetChain,
    assetDecimals,
    assetSymbol,
    canCarryData,
    chainMeta,
    nativeAsset,
} from "@/lib/chain.ts"
import { CURRENCIES, fiatInputText } from "@/lib/fiat.ts"
import { NONE } from "@/lib/format.ts"
import type { Parsed } from "@/lib/format.ts"
import { useVisibleAssets } from "@/query/token.ts"
import { useFiatCurrency, useFiatValue, useIsFiatStale } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@/ui/collapsible.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Segmented } from "@/ui/segmented.tsx"
import { MultiSelect, Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { Switch } from "@/ui/switch.tsx"
import { AddressList, AddressOption } from "@/widgets/address.tsx"
import { CryptoAmount, FiatAmount } from "@/widgets/amounts.tsx"
import { AssetMenu } from "@/widgets/asset-menu.tsx"
import { AssetLogo } from "@/widgets/logos.tsx"

const ALL_ADDRESSES = "all"

interface SourceOptionsProps {
    chain: ChainId
    addresses: readonly AddressRecord[]
    balanceFor: (addressId: number, asset: AssetId) => bigint | null
}

function SourceOptions({ chain, addresses, balanceFor }: SourceOptionsProps) {
    const native = nativeAsset(chain)
    return (
        <SelectPopup shouldMatchAnchor>
            {chainMeta(chain).canPoolSources && addresses.length > 1 ? (
                <SelectItem value={ALL_ADDRESSES}>All addresses</SelectItem>
            ) : null}
            {addresses.map((row) => {
                const rowBalance = balanceFor(row.id, native)
                return (
                    <SelectItem
                        key={row.id}
                        value={String(row.id)}
                        description={
                            rowBalance === null ? undefined : (
                                <CryptoAmount amount={rowBalance} asset={native} isCompact />
                            )
                        }
                    >
                        <AddressOption row={row} className="font-mono text-caption" />
                    </SelectItem>
                )
            })}
        </SelectPopup>
    )
}

interface SourceFieldsProps {
    chain: ChainId
    addresses: readonly AddressRecord[]
    sources: readonly AddressRecord[]
    fromError: string | undefined
    onSourcesChange: (addressIds: number[]) => void
    asset: AssetId
    onAssetChange: (asset: AssetId) => void
    balanceFor: (addressId: number, asset: AssetId) => bigint | null
    totalFor: (asset: AssetId) => bigint | null
}

export function SourceFields({
    chain,
    addresses,
    sources,
    fromError,
    onSourcesChange,
    asset,
    onAssetChange,
    balanceFor,
    totalFor,
}: SourceFieldsProps) {
    const assets = useVisibleAssets(chain)
    const first = sources.at(0) ?? null
    let sourceLabel =
        first === null ? (
            <span className="truncate font-mono text-caption">Choose an address</span>
        ) : (
            <AddressList
                addresses={sources.map((row) => row.address)}
                hasTooltip={false}
                className="font-mono text-caption"
            />
        )
    if (first !== null && sources.length === 1) {
        sourceLabel = <AddressOption row={first} className="font-mono text-caption" />
    }

    return (
        <div className="flex gap-3">
            <Field
                label="From"
                error={fromError}
                hint={
                    sources.length > 1
                        ? "Spending from several addresses together shows publicly that they are yours."
                        : undefined
                }
                className="min-w-0 flex-1"
            >
                {chainMeta(chain).canPoolSources ? (
                    <MultiSelect
                        values={sources.map((row) => String(row.id))}
                        onValuesChange={(next) => {
                            onSourcesChange(
                                next.includes(ALL_ADDRESSES)
                                    ? addresses.map((row) => row.id)
                                    : next.map(Number),
                            )
                        }}
                    >
                        <SelectTrigger className="w-full">{sourceLabel}</SelectTrigger>
                        <SourceOptions
                            chain={chain}
                            addresses={addresses}
                            balanceFor={balanceFor}
                        />
                    </MultiSelect>
                ) : (
                    <Select
                        value={first === null ? "" : String(first.id)}
                        onValueChange={(value) => {
                            onSourcesChange([Number(value)])
                        }}
                    >
                        <SelectTrigger className="w-full">{sourceLabel}</SelectTrigger>
                        <SourceOptions
                            chain={chain}
                            addresses={addresses}
                            balanceFor={balanceFor}
                        />
                    </Select>
                )}
            </Field>

            {assets.length < 2 ? null : (
                <Field label="Asset" className="w-36 shrink-0">
                    <AssetMenu
                        assets={assets}
                        asset={asset}
                        onAssetChange={onAssetChange}
                        amountFor={totalFor}
                        trigger={
                            <Button
                                variant="secondary"
                                className="w-full justify-between rounded-md border border-edge px-2"
                            >
                                <AssetLogo asset={asset} className="size-icon-md" />
                                <span className="min-w-0 flex-1 truncate text-left">
                                    {assetSymbol(asset)}
                                </span>
                                <Icon name="caret" />
                            </Button>
                        }
                    />
                </Field>
            )}
        </div>
    )
}

interface RecipientFieldProps {
    chain: ChainId
    value: string
    payee: Payee | null
    ownAddresses: readonly AddressRecord[]
    onPayeeChange: (payee: Payee) => void
    error: string | undefined
}

export function RecipientField({
    chain,
    value,
    payee,
    ownAddresses,
    onPayeeChange,
    error,
}: RecipientFieldProps) {
    const anchorRef = useRef<HTMLDivElement>(null)

    return (
        <Field label="Recipient" error={error} hint="You can also paste a payment link.">
            <div ref={anchorRef}>
                <Input
                    isMono
                    autoComplete="off"
                    spellCheck={false}
                    value={value}
                    attachment={
                        <>
                            {payee === null ? null : <Icon name="check" className="text-ok" />}
                            <ContactPicker
                                chain={chain}
                                payee={payee}
                                ownAddresses={ownAddresses}
                                anchor={anchorRef}
                                onPick={onPayeeChange}
                            />
                        </>
                    }
                    onChange={(e) => {
                        onPayeeChange({ address: e.target.value, reference: null })
                    }}
                />
            </div>
        </Field>
    )
}

interface DestinationTagFieldProps {
    chain: ChainId
    value: string
    error: string | undefined
    onValueChange: (value: string) => void
}

export function DestinationTagField({
    chain,
    value,
    error,
    onValueChange,
}: DestinationTagFieldProps) {
    if (!chainMeta(chain).hasDestinationTags) {
        return null
    }
    return (
        <Field
            label="Destination tag"
            error={error}
            hint="Use the tag supplied by the recipient. Leave blank if none is required."
        >
            <Input
                inputMode="numeric"
                autoComplete="off"
                value={value}
                onChange={(e) => {
                    onValueChange(e.target.value)
                }}
            />
        </Field>
    )
}

interface AccountDeletionFieldProps {
    chain: ChainId
    shouldDelete: boolean
    onShouldDeleteChange: (shouldDelete: boolean) => void
}

export function AccountDeletionField({
    chain,
    shouldDelete,
    onShouldDeleteChange,
}: AccountDeletionFieldProps) {
    if (!chainMeta(chain).canDeleteAccount) {
        return null
    }
    return (
        <Field
            label="Account deletion"
            hint="Sends the whole balance, reserve included, and removes this account from the ledger. The deletion fee is the network's owner reserve."
        >
            <label className="flex items-center gap-2 text-body">
                <Switch checked={shouldDelete} onCheckedChange={onShouldDeleteChange} />
                Delete account
            </label>
        </Field>
    )
}

interface CommentFieldProps {
    chain: ChainId
    value: string
    onValueChange: (value: string) => void
}

export function CommentField({ chain, value, onValueChange }: CommentFieldProps) {
    if (!chainMeta(chain).hasComments) {
        return null
    }
    return (
        <Field
            label="Comment"
            hint="Use the comment supplied by the recipient. Leave blank if none is required."
        >
            <Input
                autoComplete="off"
                value={value}
                onChange={(e) => {
                    onValueChange(e.target.value)
                }}
            />
        </Field>
    )
}

const ENTRY_ITEMS = [
    { value: "fiat", label: "Fiat" },
    { value: "units", label: "Units" },
] as const satisfies readonly { value: AmountEntry; label: string }[]

interface AmountFieldProps {
    asset: AssetId
    entry: AmountEntry
    canChooseEntry: boolean
    onEntryChange: (entry: AmountEntry) => void
    input: { entry: AmountEntry; text: string }
    parsedAmount: Parsed<Amount>
    onAmountChange: (text: string) => void
    shouldSendMax: boolean
    maxAmount: Amount | null
    onSendMax: () => void
    isLocked: boolean
    balance: bigint | null
    isUnderfunded: boolean
    error: string | undefined
}

export function AmountField({
    asset,
    entry,
    canChooseEntry,
    onEntryChange,
    input,
    parsedAmount,
    onAmountChange,
    shouldSendMax,
    maxAmount,
    onSendMax,
    isLocked,
    balance,
    isUnderfunded,
    error,
}: AmountFieldProps) {
    const currency = useFiatCurrency()
    const typedAmount = parsedAmount.isOk ? parsedAmount.value : null
    const amount = amountToBigInt(shouldSendMax ? maxAmount : typedAmount)
    const amountFiat = useFiatValue(amount, asset)
    const balanceFiat = useFiatValue(balance, asset)
    const isPriceStale = useIsFiatStale(asset)
    const limit = shouldSendMax || chainMeta(assetChain(asset)).hasSubaddresses ? null : balance
    const isWithinBalance =
        amount !== null && balance !== null && amount > ZERO_AMOUNT && amount <= balance

    let typedError: string | null = null
    if (!shouldSendMax && !parsedAmount.isOk && input.text !== "") {
        typedError = parsedAmount.error
    } else if (amount !== null && limit !== null && amount > limit) {
        typedError = "This is more than the source can spend now."
    } else if (isUnderfunded && isWithinBalance) {
        typedError = "Use Max to send what is left after the fee."
    } else if (entry === "fiat" && isPriceStale) {
        typedError = "The price is out of date."
    }

    let shown = input.text
    if (shouldSendMax || input.entry !== entry) {
        const units =
            amount === null
                ? ""
                : formatAmount(amount, assetDecimals(asset), { shouldGroup: false })
        const fiat = amountFiat === null ? "" : fiatInputText(amountFiat, currency)
        shown = entry === "fiat" ? fiat : units
    }
    const previewAmount = shouldSendMax ? amount : (amount ?? ZERO_AMOUNT)

    return (
        <Field
            label="Amount"
            error={error ?? typedError}
            hint={
                <span className="flex items-baseline justify-between gap-2">
                    <span>
                        {entry === "fiat" ? (
                            <CryptoAmount amount={previewAmount} asset={asset} />
                        ) : (
                            <FiatAmount amount={previewAmount} asset={asset} />
                        )}
                    </span>
                    <span className="inline-flex items-baseline gap-1">
                        Available
                        {balance === null ? (
                            NONE
                        ) : (
                            <>
                                <CryptoAmount amount={balance} asset={asset} />
                                {balanceFiat === null ? null : (
                                    <>
                                        <span>·</span>
                                        <FiatAmount amount={balance} asset={asset} />
                                    </>
                                )}
                            </>
                        )}
                    </span>
                </span>
            }
        >
            <Input
                isMono
                inputMode="decimal"
                autoComplete="off"
                placeholder={shouldSendMax ? "Max" : "0"}
                prefix={entry === "fiat" ? CURRENCIES[currency].prefix : undefined}
                suffix={entry === "fiat" ? undefined : ` ${assetSymbol(asset)}`}
                readOnly={isLocked}
                value={shown}
                attachment={
                    <>
                        {canChooseEntry ? (
                            <Segmented
                                value={entry}
                                items={ENTRY_ITEMS}
                                className="**:[[role=tab]]:h-4 **:[[role=tab]]:px-2"
                                onValueChange={onEntryChange}
                            />
                        ) : null}
                        {isLocked ? null : (
                            <Button variant="subtle" size="xs" onClick={onSendMax}>
                                Max
                            </Button>
                        )}
                    </>
                }
                onChange={(e) => {
                    onAmountChange(e.target.value)
                }}
            />
        </Field>
    )
}

interface AdvancedFieldsProps {
    asset: AssetId
    nonce: string
    data: string
    nonceError: string | undefined
    dataError: string | undefined
    onNonceChange: (nonce: string) => void
    onDataChange: (data: string) => void
}

export function AdvancedFields({
    asset,
    nonce,
    data,
    nonceError,
    dataError,
    onNonceChange,
    onDataChange,
}: AdvancedFieldsProps) {
    const { canPinNonce } = chainMeta(assetChain(asset))
    const hasDataField = canCarryData(asset)
    if (!canPinNonce && !hasDataField) {
        return null
    }
    return (
        <Collapsible defaultOpen={nonce !== "" || data !== ""}>
            <CollapsibleTrigger>Advanced</CollapsibleTrigger>
            <CollapsiblePanel className="space-y-3 pt-2">
                {canPinNonce ? (
                    <Field
                        label="Nonce"
                        error={nonceError}
                        hint="Reuse a pending transaction's nonce to replace it."
                    >
                        <Input
                            inputMode="numeric"
                            autoComplete="off"
                            placeholder="Next"
                            value={nonce}
                            onChange={(e) => {
                                onNonceChange(e.target.value)
                            }}
                        />
                    </Field>
                ) : null}
                {hasDataField ? (
                    <Field
                        label="Data (hex)"
                        error={dataError}
                        hint="Sent together with the amount, and calls the recipient's contract."
                    >
                        <Input
                            isMono
                            autoComplete="off"
                            spellCheck={false}
                            placeholder="None"
                            value={data}
                            onChange={(e) => {
                                onDataChange(e.target.value)
                            }}
                        />
                    </Field>
                ) : null}
            </CollapsiblePanel>
        </Collapsible>
    )
}
