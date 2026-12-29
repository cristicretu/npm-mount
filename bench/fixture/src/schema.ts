import { z } from 'zod';

export const TaskSchema = z.object({
  id: z.string().min(1),
  title: z.string().min(1),
  done: z.boolean(),
});

export type Task = z.infer<typeof TaskSchema>;

export function parseTasks(raw: unknown): Task[] {
  return z.array(TaskSchema).parse(raw);
}
