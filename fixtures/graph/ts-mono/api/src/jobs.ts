import { Queue, Worker } from 'bullmq';

export function sendWelcome(id: string): string {
  return `welcome ${id}`;
}

export function sendFarewell(id: string): string {
  return `farewell ${id}`;
}

const handlers: Record<string, (id: string) => string> = {
  welcome: sendWelcome,
  farewell: sendFarewell,
};

export function runHandler(name: string, id: string): string {
  return handlers[name](id);
}

export const emails = new Queue('account-emails');

export async function enqueueWelcome(id: string): Promise<void> {
  await emails.add('welcome', { id });
}

export const worker = new Worker('account-emails', async (job) => runHandler(job.name, job.data.id));
