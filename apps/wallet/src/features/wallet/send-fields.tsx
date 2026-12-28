import { useRef } from "react"
import type { ReactNode } from "react"

import { ContactPicker } from "@/features/wallet/contacts.tsx"
import type { Payee } from "@/features/wallet/contacts.tsx"
import type { AmountInput } from "@/features/wallet/send-state.ts"
import type {
    AddressRecord,
    Amount,
    AmountEntry,
    AssetId,
    ChainId,
    SendAmount,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { ZERO_AMOUNT, amountToBigInt, formatAmount, isZeroAmount } from "@/lib/amount.ts"
import {
    assetChain,
    assetDecimals,
    assetSymbol,
    canAssetCarryData,
    chainMeta,
    nativeAsset,
} from "@/lib/chain.ts"
import { CURRENCIES, fiatInputText } from "@/lib/fiat.ts"
import { NONE } from "@/lib/format.ts"
import type { Parsed } from "@/lib/format.ts"
import { useIpcMutation } from "@/query/mutation.ts"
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
import { notify } from "@/ui/toast.tsx"
import { AddressList, AddressOption } from "@/widgets/address.tsx"
import { CryptoAmount, FiatAmount } from "@/widgets/amounts.tsx"
import { AssetMenu } from "@/widgets/asset-menu.tsx"
import { AssetLogo } from "@/widgets/logos.tsx"

const ALL_ADDRESSES = "all"

interface SourceOptionsProps {
    chain: ChainId
    addresses: readonly AddressRecord[]
    canChooseAll: boolean
    balanceFor: (addressId: number, asset: AssetId) => bigint | null
}

function SourceOptions({ chain, addresses, canChooseAll, balanceFor }: SourceOptionsProps) {
    const native = nativeAsset(chain)
    return (
        <SelectPopup shouldMatchAnchor>
            {canChooseAll ? <SelectItem value={ALL_ADDRESSES}>All addresses</SelectItem> : null}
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

function pickedSourceIds(
    picked: readonly string[],
    addresses: readonly AddressRecord[],
    wasAll: boolean,
): number[] {
    const hasAll = picked.includes(ALL_ADDRESSES)
    if (hasAll && !wasAll) {
        return addresses.map((row) => row.id)
    }
    return wasAll && !hasAll
        ? addresses.slice(0, 1).map((row) => row.id)
        : picked.filter((value) => value !== ALL_ADDRESSES).map(Number)
}

function poolHint(sourceCount: number): string {
    return sourceCount > 1
        ? "Coins from several addresses spent together show publicly that they are yours."
        : "Any coin at this address can be spent. To hold one back, keep it at another address."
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
    const { canPoolSources } = chainMeta(chain)
    const first = sources.at(0) ?? null
    const canChooseAll = canPoolSources && addresses.length > 1
    const isAll = canChooseAll && sources.length === addresses.length
    const sourceValues = sources.map((row) => String(row.id))
    let sourceLabel = (
        <AddressList
            addresses={sources.map((row) => row.address)}
            hasTooltip={false}
            className="font-mono text-caption"
        />
    )
    if (first === null) {
        sourceLabel = <span className="truncate font-mono text-caption">Choose an address</span>
    } else if (isAll) {
        sourceLabel = <span className="truncate text-caption">All addresses</span>
    } else if (sources.length === 1) {
        sourceLabel = <AddressOption row={first} className="font-mono text-caption" />
    }

    return (
        <div className="flex gap-3">
            <Field
                label="From"
                error={fromError}
                hint={canPoolSources ? poolHint(sources.length) : undefined}
                className="min-w-0 flex-1"
            >
                {canPoolSources ? (
                    <MultiSelect
                        values={isAll ? [ALL_ADDRESSES, ...sourceValues] : sourceValues}
                        onValuesChange={(next) => {
                            onSourcesChange(pickedSourceIds(next, addresses, isAll))
                        }}
                    >
                        <SelectTrigger className="w-full">{sourceLabel}</SelectTrigger>
                        <SourceOptions
                            chain={chain}
                            addresses={addresses}
                            canChooseAll={canChooseAll}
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
                            canChooseAll={canChooseAll}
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

const MAX_QR_IMAGE_BYTES = 32 * 1024 * 1024
const QR_IMAGE_TYPES = "image/png,image/jpeg"
const QR_FAILURE_TITLE = "Could not read the QR code"

interface RecipientFieldProps {
    chain: ChainId
    value: string
    payee: Payee | null
    ownAddresses: readonly AddressRecord[]
    onValueChange: (value: string) => void
    onPayeePick: (payee: Payee) => void
    error: string | undefined
}

export function RecipientField({
    chain,
    value,
    payee,
    ownAddresses,
    onValueChange,
    onPayeePick,
    error,
}: RecipientFieldProps) {
    const anchorRef = useRef<HTMLDivElement>(null)
    const fileRef = useRef<HTMLInputElement>(null)
    const readCode = useIpcMutation<string, string>({
        mutationFn: ipc.readQrCode,
        errorTitle: QR_FAILURE_TITLE,
        onDone: (text) => {
            onValueChange(text)
        },
    })

    function readImage(file: File): void {
        if (file.size > MAX_QR_IMAGE_BYTES) {
            notify.failure(QR_FAILURE_TITLE, "This image is too large. Crop it to the QR code.")
            return
        }
        const reader = new FileReader()
        reader.addEventListener("load", () => {
            if (typeof reader.result === "string") {
                readCode.mutate(reader.result)
            }
        })
        reader.addEventListener("error", () => {
            notify.failure(QR_FAILURE_TITLE, "That file could not be read.")
        })
        reader.readAsDataURL(file)
    }

    return (
        <Field
            label="Recipient"
            error={error}
            hint="You can also paste a payment link or an image of a QR code."
        >
            <div ref={anchorRef}>
                <input
                    ref={fileRef}
                    type="file"
                    accept={QR_IMAGE_TYPES}
                    className="hidden"
                    onChange={(e) => {
                        const file = e.target.files?.[0]
                        e.target.value = ""
                        if (file !== undefined) {
                            readImage(file)
                        }
                    }}
                />
                <Input
                    isMono
                    autoComplete="off"
                    spellCheck={false}
                    readOnly={readCode.isPending}
                    value={value}
                    attachment={
                        <>
                            {payee === null ? null : <Icon name="check" className="text-ok" />}
                            <Button
                                variant="subtle"
                                size="xs"
                                isLoading={readCode.isPending}
                                onClick={() => {
                                    fileRef.current?.click()
                                }}
                            >
                                QR image
                            </Button>
                            <ContactPicker
                                chain={chain}
                                payee={payee}
                                ownAddresses={ownAddresses}
                                anchor={anchorRef}
                                onPick={onPayeePick}
                            />
                        </>
                    }
                    onChange={(e) => {
                        onValueChange(e.target.value)
                    }}
                    onPaste={(e) => {
                        const [file] = e.clipboardData.files
                        if (
                            file !== undefined &&
                            e.clipboardData.getData("text/plain") === "" &&
                            !readCode.isPending
                        ) {
                            e.preventDefault()
                            readImage(file)
                        }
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
            hint="Use the comment supplied by the recipient. Leave blank if none is required. Comments are public."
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
    input: AmountInput
    parsedAmount: Parsed<SendAmount>
    onAmountChange: (text: string) => void
    maxAmount: Amount | null
    onSendMax: () => void
    isLocked: boolean
    balance: bigint | null
    accountBalance: bigint | null
    isPartHeld: boolean
    isFeeUncovered: boolean
    linkAmount: Amount | null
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
    maxAmount,
    onSendMax,
    isLocked,
    balance,
    accountBalance,
    isPartHeld,
    isFeeUncovered,
    linkAmount,
    error,
}: AmountFieldProps) {
    const currency = useFiatCurrency()
    const isMax = input.kind === "max"
    const typedAmount =
        parsedAmount.isOk && parsedAmount.value.kind === "exact" ? parsedAmount.value.value : null
    const amount = isMax ? maxAmount : typedAmount
    const amountFiat = useFiatValue(amount, asset)
    const balanceFiat = useFiatValue(balance, asset)
    const isPriceStale = useIsFiatStale(asset)
    const typedError = !isMax && !parsedAmount.isOk && input.text !== "" ? parsedAmount.error : null

    let shown = ""
    if (!isMax && input.entry === entry) {
        shown = input.text
    } else if (entry === "fiat") {
        shown = amountFiat === null ? "" : fiatInputText(amountFiat, currency)
    } else if (amount !== null) {
        shown = formatAmount(amount, assetDecimals(asset), { shouldGroup: false })
    }
    const isMaxUnknown = isMax && shown === ""

    const typedUnits = amountToBigInt(typedAmount)
    let balanceNote: string | null = null
    if (
        typedUnits !== null &&
        balance !== null &&
        accountBalance !== null &&
        typedUnits > balance
    ) {
        if (typedUnits <= accountBalance) {
            balanceNote = "This also spends coins of your other addresses."
        } else {
            balanceNote = isPartHeld
                ? "This is more than you can spend now."
                : "This is more than your balance."
        }
    } else if (isFeeUncovered && typedAmount !== null && !isZeroAmount(typedAmount)) {
        balanceNote = "Use Max to send what is left after the fee."
    }

    let converted: ReactNode = NONE
    if (!isMax || amount !== null) {
        converted =
            entry === "fiat" ? (
                <CryptoAmount amount={amount ?? ZERO_AMOUNT} asset={asset} />
            ) : (
                <FiatAmount amount={amount ?? ZERO_AMOUNT} asset={asset} />
            )
    }

    return (
        <Field
            label="Amount"
            error={error ?? typedError}
            hint={
                <>
                    <span className="flex items-baseline justify-between gap-2">
                        <span>{converted}</span>
                        <span className="inline-flex items-baseline gap-1">
                            {isPartHeld ? "Can be spent" : "Balance"}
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
                    {balanceNote === null ? null : (
                        <span className="block text-warn">{balanceNote}</span>
                    )}
                    {linkAmount === null || linkAmount === typedAmount ? null : (
                        <span className="block text-warn">
                            {"The payment link asks for "}
                            <CryptoAmount amount={linkAmount} asset={asset} />.
                        </span>
                    )}
                    {entry === "fiat" && isPriceStale ? (
                        <span className="block text-warn">
                            {`The price is out of date. Check the amount in ${assetSymbol(asset)}.`}
                        </span>
                    ) : null}
                </>
            }
        >
            <Input
                isMono
                inputMode="decimal"
                autoComplete="off"
                placeholder={isMax ? "Max" : "0"}
                prefix={entry === "fiat" && !isMaxUnknown ? CURRENCIES[currency].prefix : undefined}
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
    const canCarryData = canAssetCarryData(asset)
    if (!canPinNonce && !canCarryData) {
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
                {canCarryData ? (
                    <Field
                        label="Data (hex)"
                        error={dataError}
                        hint="Sent together with the amount, and calls the recipient's contract. The amount can be 0."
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
