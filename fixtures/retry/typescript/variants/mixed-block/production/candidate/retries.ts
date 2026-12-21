export function retries(value: number | null): number {
  const count = Math.min(value || 3, 5);
  return count;
}
