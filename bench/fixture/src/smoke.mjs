import { z } from 'zod';
import { clsx } from 'clsx';
import React from 'react';

const schema = z.object({ ok: z.boolean(), label: z.string() });
const parsed = schema.parse({ ok: true, label: clsx('a', true && 'b') });
console.log(JSON.stringify({ parsed, reactVersion: React.version }));
