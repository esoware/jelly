import type { UseMutationResult } from "@tanstack/react-query"

import type { AccountInput, AccountPreview, ChainId } from "@/ipc/bindings.gen.ts"
import type { IpcError } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { formatDay, parsePastDate } from "@/lib/format.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Checkbox } from "@/ui/checkbox.tsx"
import { Field } from "@/ui/field.tsx"
import { Input } from "@/ui/input.tsx"
import { Mono } from "@/ui/mono.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { Textarea } from "@/ui/textarea.tsx"
import { useSecretScreen } from "@/widgets/secret-reveal.tsx"

export const MONERO: ChainId = "monero"

type MoneroSource = "derived" | "imported"

export interface MoneroForm {
    source: MoneroSource
    words: string
    offsetPassphrase: string
    isAddressConfirmed: boolean
    firstPaymentDate: string
}

export type MoneroErrors = Partial<Record<"words" | "address" | "firstPaymentDate", string>>

type MoneroPreview = Pick<
    UseMutationResult<AccountPreview, IpcError, void>,
    "data" | "error" | "isPending" | "mutate" | "reset"
>

export const EMPTY_MONERO_FORM: MoneroForm = {
    source: "derived",
    words: "",
    offsetPassphrase: "",
    isAddressConfirmed: false,
    firstPaymentDate: "",
}

function hasDateField(
    form: MoneroForm,
    preview: AccountPreview | undefined,
    isRestoring: boolean,
): boolean {
    return form.source === "imported" ? preview?.birthdayUnixSecs === null : isRestoring
}

export function offsetPassphraseOf(form: MoneroForm): string | null {
    return form.offsetPassphrase === "" ? null : form.offsetPassphrase
}

export function validateMonero(
    form: MoneroForm,
    preview: AccountPreview | undefined,
    isRestoring: boolean,
): MoneroErrors {
    const errors: MoneroErrors = {}
    if (form.source === "imported") {
        if (form.words.trim() === "") {
            errors.words = "Enter your Monero seed."
        } else if (preview === undefined) {
            errors.address = "Show the address and compare it first."
        } else if (!form.isAddressConfirmed) {
            errors.address = "Confirm that this is your address."
        }
    }
    if (hasDateField(form, preview, isRestoring)) {
        const parsed = parsePastDate(form.firstPaymentDate)
        if (!parsed.isOk) {
            errors.firstPaymentDate = parsed.error
        }
    }
    return errors
}

export function moneroAccount(
    form: MoneroForm,
    preview: AccountPreview | undefined,
): AccountInput | null {
    return form.source === "imported" && preview !== undefined
        ? {
              chain: MONERO,
              words: form.words,
              passphrase: offsetPassphraseOf(form),
              address: preview.address,
          }
        : null
}

export function firstPaymentUnixSecs(
    form: MoneroForm,
    preview: AccountPreview | undefined,
    isRestoring: boolean,
): number | null {
    if (!hasDateField(form, preview, isRestoring)) {
        return null
    }
    const parsed = parsePastDate(form.firstPaymentDate)
    return parsed.isOk ? parsed.value : null
}

const SOURCES: readonly MoneroSource[] = ["derived", "imported"]

const SOURCE_LABELS: Record<MoneroSource, string> = {
    derived: "From the seed phrase",
    imported: "From another Monero wallet",
}

const DATE_HINT =
    "Jelly then scans Monero from about that day, which takes far less time. Leave blank if you are not sure, since a date that is too late hides older payments."

const IMPORTED_DATE_HINT = `${DATE_HINT} Without a date, Jelly scans from January 2017, which takes much longer.`

interface FirstPaymentFieldProps {
    hint: string
    value: string
    error: string | undefined
    onValueChange: (value: string) => void
}

function FirstPaymentField({ hint, value, error, onValueChange }: FirstPaymentFieldProps) {
    return (
        <Field label="First Monero payment, if you know the date" error={error} hint={hint}>
            <Input
                isMono
                autoComplete="off"
                placeholder="2023-05-31"
                value={value}
                onChange={(e) => {
                    onValueChange(e.target.value)
                }}
            />
        </Field>
    )
}

interface AddressCheckProps {
    preview: AccountPreview
    isConfirmed: boolean
    onConfirmedChange: (isConfirmed: boolean) => void
}

function AddressCheck({ preview, isConfirmed, onConfirmedChange }: AddressCheckProps) {
    return (
        <>
            <Field
                label="Primary address"
                hint="Compare it with the address in your other wallet. If it differs, a word or the passphrase is wrong."
            >
                <Mono value={preview.address} />
            </Field>
            <label className="flex items-center gap-2 text-body">
                <Checkbox checked={isConfirmed} onCheckedChange={onConfirmedChange} />
                This is my address
            </label>
            {preview.birthdayUnixSecs === null ? null : (
                <Field label="Made around">
                    <p className="text-body">{formatDay(preview.birthdayUnixSecs)}</p>
                </Field>
            )}
        </>
    )
}

interface ImportedAccountFieldsProps {
    form: MoneroForm
    errors: MoneroErrors
    preview: MoneroPreview
    onChange: (patch: Partial<MoneroForm>) => void
}

function ImportedAccountFields({ form, errors, preview, onChange }: ImportedAccountFieldsProps) {
    useSecretScreen()

    function handleSeedChange(patch: Partial<MoneroForm>): void {
        preview.reset()
        onChange({ ...patch, isAddressConfirmed: false })
    }

    return (
        <>
            <Field
                label="Monero seed"
                error={errors.words}
                hint="Enter the 25 words, or the 16 words of a Polyseed. Close any screen sharing first."
            >
                <Textarea
                    rows={3}
                    autoComplete="off"
                    spellCheck={false}
                    value={form.words}
                    onChange={(e) => {
                        handleSeedChange({ words: e.target.value })
                    }}
                />
            </Field>
            <Field
                label="Seed offset passphrase"
                hint="Leave blank unless you set one for this seed. A wrong one opens another account, so check the address."
            >
                <PasswordInput
                    autoComplete="off"
                    value={form.offsetPassphrase}
                    onChange={(e) => {
                        handleSeedChange({ offsetPassphrase: e.target.value })
                    }}
                />
            </Field>

            {preview.data === undefined ? (
                <div className="flex items-center gap-3">
                    <Button
                        variant="secondary"
                        size="sm"
                        isLoading={preview.isPending}
                        disabled={form.words.trim() === ""}
                        onClick={() => {
                            preview.mutate()
                        }}
                    >
                        Show address
                    </Button>
                    {errors.address === undefined ? null : (
                        <span className="text-caption text-danger">{errors.address}</span>
                    )}
                </div>
            ) : (
                <>
                    <AddressCheck
                        preview={preview.data}
                        isConfirmed={form.isAddressConfirmed}
                        onConfirmedChange={(isAddressConfirmed) => {
                            onChange({ isAddressConfirmed })
                        }}
                    />
                    {errors.address === undefined ? null : (
                        <p className="text-caption text-danger">{errors.address}</p>
                    )}
                    <Callout heading="Jelly cannot see very old coins">
                        Coins you received before October 2017 or mined before December 2019 may not
                        appear here. They are not lost. Open this seed in the official Monero wallet
                        and send them to the address above to see them in Jelly.
                    </Callout>
                </>
            )}
            {preview.error === null ? null : (
                <Callout tone="danger" heading="Could not read the Monero seed">
                    {describeFailure(preview.error)}
                </Callout>
            )}
        </>
    )
}

interface MoneroFieldsProps {
    form: MoneroForm
    errors: MoneroErrors
    preview: MoneroPreview
    isRestoring: boolean
    onChange: (patch: Partial<MoneroForm>) => void
}

export function MoneroFields({ form, errors, preview, isRestoring, onChange }: MoneroFieldsProps) {
    return (
        <>
            <Field
                label="Monero account"
                hint="Choose the second if you already have a Monero seed of 25 or 16 words. You cannot change this later."
            >
                <Select
                    value={form.source}
                    onValueChange={(source) => {
                        preview.reset()
                        onChange({
                            source,
                            words: "",
                            offsetPassphrase: "",
                            isAddressConfirmed: false,
                        })
                    }}
                >
                    <SelectTrigger className="w-full">{SOURCE_LABELS[form.source]}</SelectTrigger>
                    <SelectPopup>
                        {SOURCES.map((source) => (
                            <SelectItem key={source} value={source}>
                                {SOURCE_LABELS[source]}
                            </SelectItem>
                        ))}
                    </SelectPopup>
                </Select>
            </Field>

            {form.source === "imported" ? (
                <ImportedAccountFields
                    form={form}
                    errors={errors}
                    preview={preview}
                    onChange={onChange}
                />
            ) : null}

            {hasDateField(form, preview.data, isRestoring) ? (
                <FirstPaymentField
                    hint={form.source === "imported" ? IMPORTED_DATE_HINT : DATE_HINT}
                    value={form.firstPaymentDate}
                    error={errors.firstPaymentDate}
                    onValueChange={(firstPaymentDate) => {
                        onChange({ firstPaymentDate })
                    }}
                />
            ) : null}
        </>
    )
}
