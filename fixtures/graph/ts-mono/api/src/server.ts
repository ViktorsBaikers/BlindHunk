import { renderDate } from '@acme/web';
import express from 'express';
import { getUser } from './handlers';

export const app = express();

app.get('/users/:id', getUser);

export function bootedOn(): string {
  return renderDate(new Date(0));
}
