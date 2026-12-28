import { Icon } from "@/ui/icon.tsx"
import { Input, InputButton } from "@/ui/input.tsx"

interface SearchInputProps {
    value: string
    onValueChange: (value: string) => void
}

export function SearchInput({ value, onValueChange }: SearchInputProps) {
    return (
        <Input
            size="sm"
            placeholder="Search"
            autoComplete="off"
            spellCheck={false}
            className="w-44"
            value={value}
            icon={<Icon name="search" />}
            attachment={
                value === "" ? null : (
                    <InputButton
                        onClick={() => {
                            onValueChange("")
                        }}
                    >
                        <Icon name="close" />
                    </InputButton>
                )
            }
            onChange={(e) => {
                onValueChange(e.target.value)
            }}
            onKeyDown={(e) => {
                if (e.key === "Escape" && value !== "") {
                    e.preventDefault()
                    onValueChange("")
                }
            }}
        />
    )
}
