import React, { useState } from 'react';
import { clsx } from 'clsx';
import { Check, Plus } from 'lucide-react';
import { parseTasks, type Task } from './schema';

const INITIAL: Task[] = parseTasks([
  { id: '1', title: 'Mount virtual node_modules', done: true },
  { id: '2', title: 'Run parallel agent worktrees', done: false },
]);

export function App() {
  const [tasks, setTasks] = useState<Task[]>(INITIAL);
  const toggle = (id: string) =>
    setTasks((prev) => prev.map((t) => (t.id === id ? { ...t, done: !t.done } : t)));
  return (
    <main>
      <h1>Tasks ({tasks.length})</h1>
      <ul>
        {tasks.map((t) => (
          <li key={t.id} className={clsx('item', t.done && 'done')} onClick={() => toggle(t.id)}>
            {t.done ? <Check size={14} /> : <Plus size={14} />}
            <span>{t.title}</span>
          </li>
        ))}
      </ul>
    </main>
  );
}
