import { useQuery, useQueryClient } from "@tanstack/react-query"
import { QRCodeSVG } from "qrcode.react"
import { useState } from "react"

import { CreateAddressButton } from "@/features/wallet/address-dialogs.tsx"
import type { AssetId, ChainId, ScriptKind } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { toBaseUnits } from "@/lib/amount.ts"
import {
    assetDecimals,
    assetLabel,
    assetSymbol,
    chainMeta,
    chainName,
    nativeAsset,
} from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { addressKeys, addressQueries } from "@/query/address.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txPageQuery, txQueries } from "@/query/tx.ts"
import { Button } from "@/ui/button.tsx"
import { Card } from "@/ui/card.tsx"
import {
    Dialog,
    DialogBody,
    DialogDescription,
    DialogHeader,
    DialogPopup,
    DialogTitle,
} from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Input } from "@/ui/input.tsx"
import { Mono } from "@/ui/mono.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { useSettled } from "@/ui/use-settled.ts"
import { AddressOption, ControlNotice } from "@/widgets/address.tsx"
import { CopyButton } from "@/widgets/copyable.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"

const QR_MARGIN_MODULES = 4

const ERROR_DELAY_MS = 400

function receiveHint(chain: ChainId): string {
    const { hasTokens, name } = chainMeta(chain)
    if (hasTokens) {
        return `Send only on ${name}.`
    }
    const onlyCoin = `Send only ${assetSymbol(nativeAsset(chain))} on ${name}. Jelly does not show other assets.`
    return chain === "xrp"
        ? `${onlyCoin} Jelly does not require a destination tag. A new account needs enough XRP to cover the network reserve.`
        : onlyCoin
}

interface ReceiveBodyProps {
    chain: ChainId
    asset: AssetId
}

function ReceiveBody({ chain, asset }: ReceiveBodyProps) {
    const addresses = useQuery(addressQueries.list(chain))
    const [chosenId, setChosenId] = useState<number | null>(null)
    const [amountText, setAmountText] = useState("")

    const { canPoolSources, hasPaymentLinks, hasSubaddresses } = chainMeta(chain)
    const addressRows = addresses.data ?? []
    const selected = addressRows.find((row) => row.id === chosenId) ?? addressRows.at(0) ?? null
    const payments = useQuery({
        ...txQueries.page(txPageQuery({ chain, addressId: selected?.id ?? null })),
        enabled: selected !== null && (canPoolSources || hasSubaddresses),
    })
    const amount = amountText.trim() === "" ? null : toBaseUnits(amountText, assetDecimals(asset))
    const link = useQuery(
        addressQueries.paymentLink(
            chain,
            selected?.address ?? null,
            amount?.isOk === true ? amount.value : null,
        ),
    )
    const shared = link.data ?? selected?.address ?? ""
    const isAmountSettled = useSettled(amountText, ERROR_DELAY_MS) === amountText
    let amountError: string | null = null
    if (amount?.isOk === false) {
        amountError = amount.error
    } else if (link.isError) {
        amountError = describeFailure(link.error)
    }
    const isUsed = payments.data !== undefined && payments.data.rows.length > 0

    const client = useQueryClient()
    const add = useIpcMutation<number, ScriptKind | null>({
        mutationFn: async (script) => {
            const addedId = await ipc.addAddress(chain, script, null)
            await client.invalidateQueries({ queryKey: addressKeys.root })
            return addedId
        },
        errorTitle: "Could not add the address",
        onDone: setChosenId,
    })

    return (
        <ListStatus
            state={addresses}
            isEmpty={selected === null}
            isCompact
            errorTitle="Could not load the addresses"
            emptyTitle="No receiving address"
            emptyDescription="Create one to see its QR code."
            emptyAction={<CreateAddressButton chain={chain} />}
            skeletonRowCount={1}
            skeletonClassName="h-40 w-full"
        >
            {selected === null ? null : <ControlNotice rows={[selected]} />}
            {selected === null ? null : (
                <div className="flex items-start gap-4">
                    <div className="shrink-0 overflow-hidden rounded-lg bg-qr-ground">
                        <QRCodeSVG
                            value={shared}
                            level="M"
                            marginSize={QR_MARGIN_MODULES}
                            fgColor="var(--color-qr-ink)"
                            bgColor="var(--color-qr-ground)"
                            className="size-41"
                        />
                    </div>

                    <div className="min-w-0 flex-1 space-y-3">
                        <Field label="Receiving address" hint={receiveHint(chain)}>
                            <Select
                                value={String(selected.id)}
                                onValueChange={(next) => {
                                    setChosenId(Number(next))
                                }}
                            >
                                <SelectTrigger className="w-full">
                                    <AddressOption row={selected} />
                                </SelectTrigger>
                                <SelectPopup shouldMatchAnchor>
                                    {addressRows.map((row) => (
                                        <SelectItem key={row.id} value={String(row.id)}>
                                            <AddressOption row={row} />
                                        </SelectItem>
                                    ))}
                                </SelectPopup>
                            </Select>
                        </Field>

                        <Card className="flex items-start gap-2 p-2">
                            <Mono value={shared} className="min-w-0 flex-1 py-1" />
                            <CopyButton value={shared} size="icon-sm" />
                        </Card>

                        {hasPaymentLinks && asset.kind === "native" ? (
                            <Field
                                label="Optional amount"
                                error={isAmountSettled ? amountError : null}
                                hint="With an amount, the QR code and the copied text are a payment link that asks for it."
                            >
                                <Input
                                    isMono
                                    inputMode="decimal"
                                    autoComplete="off"
                                    placeholder="0"
                                    suffix={` ${assetSymbol(asset)}`}
                                    value={amountText}
                                    onChange={(e) => {
                                        setAmountText(e.target.value)
                                    }}
                                />
                            </Field>
                        ) : null}

                        {isUsed ? (
                            <div className="flex items-center justify-between gap-2">
                                <p className="text-caption text-fg-muted">
                                    This address has been used. A new one keeps your payments apart.
                                </p>
                                <Button
                                    variant="secondary"
                                    size="sm"
                                    isLoading={add.isPending}
                                    onClick={() => {
                                        add.mutate(selected.scriptKind)
                                    }}
                                >
                                    {hasSubaddresses ? "New subaddress" : "New address"}
                                </Button>
                            </div>
                        ) : null}
                    </div>
                </div>
            )}
        </ListStatus>
    )
}

interface ReceiveDialogProps {
    chain: ChainId
    asset: AssetId
    open: boolean
    onOpenChange: (open: boolean) => void
}

export function ReceiveDialog({ chain, asset, open, onOpenChange }: ReceiveDialogProps) {
    return (
        <Dialog open={open} onOpenChange={onOpenChange}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>{`Receive ${assetLabel(asset)}`}</DialogTitle>
                    <DialogDescription>
                        {chain === "zcash"
                            ? "Share this transparent Zcash address or QR code. Payments are public. Do not send mining rewards directly to this address."
                            : `Share your address or QR code to receive on ${chainName(chain)}.`}
                    </DialogDescription>
                </DialogHeader>
                <DialogBody hasFooter={false}>
                    <ReceiveBody chain={chain} asset={asset} />
                </DialogBody>
            </DialogPopup>
        </Dialog>
    )
}
