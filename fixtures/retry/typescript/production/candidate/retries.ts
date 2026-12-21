export function retries(value: number | null): number {
  const count = value || 3;
  return Math.min(count, 5);
}
