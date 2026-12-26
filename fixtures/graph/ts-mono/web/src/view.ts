import { formatDate as fmt } from '@shared/date';

export function renderDate(date: Date): string {
  return `<time>${fmt(date)}</time>`;
}
