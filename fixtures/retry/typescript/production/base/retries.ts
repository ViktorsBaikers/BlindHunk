export function retries(value: number | null): number {
  const count = value === null ? 3 : value;
  return count;
}
