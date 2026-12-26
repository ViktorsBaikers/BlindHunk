import { formatDate } from '@shared/all';

export function legacyStamp(): string {
  return formatDate(new Date(0));
}
