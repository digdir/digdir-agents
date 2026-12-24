/// `bytes` as people read a disk's size: in the largest decimal unit it fills, with one decimal below ten.
export function size(bytes: number): string {
  const units = ["kB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = "B";
  for (const next of units) {
    if (value < 1000) break;
    value /= 1000;
    unit = next;
  }
  const shown = value < 10 && unit !== "B" ? value.toFixed(1).replace(/\.0$/, "") : Math.round(value).toString();
  return `${shown} ${unit}`;
}

export const plural = (count: number, one: string, many: string) => `${count} ${count === 1 ? one : many}`;
