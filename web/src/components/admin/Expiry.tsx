import { formatDate } from "../../lib/format";
import { Field, Select } from "../ui";

const EXPIRY_DAYS = [7, 30, 90, 180, 365];

/** When a key made now expires, in Unix seconds. */
export const expiresIn = (days: number, maxDays: number) =>
  Math.floor(Date.now() / 1000) + Math.min(days, maxDays) * 86400;

/** How long a new key lasts. That of an existing one can't be changed. */
export function Expiry({
  existing,
  days,
  maxDays,
  onChange,
}: {
  /** Unix seconds. */
  existing?: number;
  days: number;
  maxDays: number;
  onChange: (days: number) => void;
}) {
  if (existing !== undefined)
    return (
      <Field group label="Expires">
        <div className="flex h-9 items-center text-[13px] text-fg-muted">{formatDate(existing)}</div>
      </Field>
    );
  return (
    <Field label="Expires in">
      <Select className="h-9 w-full" value={days} onChange={(e) => onChange(Number(e.target.value))}>
        {EXPIRY_DAYS.filter((d) => d <= maxDays).map((d) => (
          <option key={d} value={d}>
            {d} days
          </option>
        ))}
      </Select>
    </Field>
  );
}
