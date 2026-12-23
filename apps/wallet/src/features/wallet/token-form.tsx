import { useRef, useState } from "react"

import type { ChainId, LogoRecord, LogoSource } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { explorerAddressUrl } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { Button } from "@/ui/button.tsx"
import { Card } from "@/ui/card.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input, InputButton } from "@/ui/input.tsx"
import { Mono } from "@/ui/mono.tsx"
import { Spinner } from "@/ui/spinner.tsx"
import { ExplorerActions } from "@/widgets/address.tsx"
import { CopyButton } from "@/widgets/copyable.tsx"
import { TokenAvatar } from "@/widgets/logos.tsx"

const MAX_NAME_CHARS = 64
const MAX_SYMBOL_CHARS = 16

const MAX_IMAGE_BYTES = 5 * 1024 * 1024
const IMAGE_TYPES = "image/png,image/jpeg,image/webp,image/gif"

export interface TokenLabel {
    name: string
    symbol: string
    logo: LogoRecord | null
}

interface LabelFieldsProps {
    label: TokenLabel
    contract: string
    isLogoPending?: boolean | undefined
    onChange: (label: Partial<TokenLabel>) => void
}

export function LabelFields({
    label,
    contract,
    isLogoPending = false,
    onChange,
}: LabelFieldsProps) {
    const fileRef = useRef<HTMLInputElement>(null)
    const [link, setLink] = useState<string | null>(null)
    const [fileError, setFileError] = useState<string | null>(null)
    const draw = useIpcMutation<LogoRecord, LogoSource>({
        mutationFn: ipc.drawTokenLogo,
        errorTitle: "Could not use that image",
        onDone: (logo) => {
            setLink(null)
            onChange({ logo })
        },
    })
    const isDrawing = draw.isPending || isLogoPending
    const drawError = draw.error === null ? null : describeFailure(draw.error)

    function drawFile(file: File): void {
        draw.reset()
        if (file.size > MAX_IMAGE_BYTES) {
            setFileError("Choose an image under 5 MB.")
            return
        }
        setFileError(null)
        const reader = new FileReader()
        reader.addEventListener("load", () => {
            if (typeof reader.result === "string") {
                draw.mutate({ kind: "file", value: reader.result })
            }
        })
        reader.addEventListener("error", () => {
            setFileError("That file could not be read.")
        })
        reader.readAsDataURL(file)
    }

    return (
        <>
            <div className="flex items-end gap-3">
                <span className="relative flex size-12 shrink-0">
                    <TokenAvatar
                        symbol={label.symbol}
                        contract={contract}
                        logo={label.logo}
                        className="size-full"
                    />
                    {isDrawing ? (
                        <span className="absolute inset-0 flex items-center justify-center rounded-full bg-logo-cover text-fg">
                            <Spinner />
                        </span>
                    ) : null}
                </span>
                <input
                    ref={fileRef}
                    type="file"
                    accept={IMAGE_TYPES}
                    className="hidden"
                    onChange={(e) => {
                        const file = e.target.files?.[0]
                        e.target.value = ""
                        if (file !== undefined) {
                            drawFile(file)
                        }
                    }}
                />
                <Field label="Name" className="min-w-0 flex-1">
                    <Input
                        autoComplete="off"
                        spellCheck={false}
                        maxLength={MAX_NAME_CHARS}
                        value={label.name}
                        onChange={(e) => {
                            onChange({ name: e.target.value })
                        }}
                    />
                </Field>
                <Field label="Ticker" className="w-24 shrink-0">
                    <Input
                        autoComplete="off"
                        spellCheck={false}
                        maxLength={MAX_SYMBOL_CHARS}
                        value={label.symbol}
                        onChange={(e) => {
                            onChange({ symbol: e.target.value })
                        }}
                    />
                </Field>
            </div>
            {link === null ? (
                <div className="flex flex-wrap gap-2">
                    <Button
                        size="sm"
                        variant="secondary"
                        disabled={draw.isPending}
                        onClick={() => {
                            fileRef.current?.click()
                        }}
                    >
                        <Icon name="add" />
                        Upload logo
                    </Button>
                    <Button
                        size="sm"
                        variant="secondary"
                        disabled={draw.isPending}
                        onClick={() => {
                            draw.reset()
                            setFileError(null)
                            setLink("")
                        }}
                    >
                        <Icon name="external" />
                        Use a link
                    </Button>
                    {label.logo === null ? null : (
                        <Button
                            size="sm"
                            variant="ghost-danger"
                            disabled={draw.isPending}
                            onClick={() => {
                                onChange({ logo: null })
                            }}
                        >
                            <Icon name="remove" />
                            Remove
                        </Button>
                    )}
                </div>
            ) : (
                <Field label="Image link" error={drawError}>
                    <Input
                        autoFocus
                        autoComplete="off"
                        spellCheck={false}
                        value={link}
                        attachment={
                            <>
                                <Button
                                    variant="subtle"
                                    size="xs"
                                    isLoading={draw.isPending}
                                    disabled={link.trim() === ""}
                                    onClick={() => {
                                        draw.mutate({ kind: "link", value: link.trim() })
                                    }}
                                >
                                    Use
                                </Button>
                                <InputButton
                                    onClick={() => {
                                        setLink(null)
                                    }}
                                >
                                    <Icon name="close" />
                                </InputButton>
                            </>
                        }
                        onChange={(e) => {
                            draw.reset()
                            setLink(e.target.value)
                        }}
                        onKeyDown={(e) => {
                            if (e.key !== "Enter") {
                                return
                            }
                            e.preventDefault()
                            if (link.trim() !== "") {
                                draw.mutate({ kind: "link", value: link.trim() })
                            }
                        }}
                    />
                </Field>
            )}
            {link === null && (fileError !== null || drawError !== null) ? (
                <p className="text-caption text-danger">{fileError ?? drawError}</p>
            ) : null}
        </>
    )
}

interface ContractCardProps {
    chain: ChainId
    contract: string
}

export function ContractCard({ chain, contract }: ContractCardProps) {
    const url = explorerAddressUrl(chain, contract)
    return (
        <Card className="space-y-2 p-3">
            <div className="flex items-center justify-between gap-2">
                <span className="text-caption text-fg-muted">Contract</span>
                <CopyButton value={contract} />
            </div>
            <Mono value={contract} className="block font-medium" />
            {url === null ? null : (
                <div className="flex flex-wrap gap-2">
                    <ExplorerActions
                        url={url}
                        onOpen={() => ipc.openAddressExplorer(chain, contract)}
                    />
                </div>
            )}
        </Card>
    )
}
