import { formatDate } from '@acme/shared';

export interface User {
  id: string;
  joined: string;
}

export function findUser(db: { query(sql: string, values: string[]): User }, id: string): User {
  return db.query('SELECT id, joined FROM users WHERE id = $1', [id]);
}

export function getUser(req: { params: { id: string } }, res: { json(body: unknown): void }): void {
  const base = process.env.API_URL ?? 'https://users.acme.internal';
  res.json({ id: req.params.id, at: formatDate(new Date(0)), base });
}
