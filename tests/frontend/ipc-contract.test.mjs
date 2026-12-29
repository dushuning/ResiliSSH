import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import ts from 'typescript';

const types = readFileSync(new URL('../../src/app/types.ts', import.meta.url), 'utf8');
const source = ts.createSourceFile('types.ts', types, ts.ScriptTarget.Latest, true);
const rustSources = ['src/lib.rs','core/src/probe.rs','core/src/sftp/browse.rs','core/src/sftp/failure.rs','core/src/checkpoint.rs','core/src/download_checkpoint.rs'].map(path => readFileSync(new URL(`../../src-tauri/${path}`, import.meta.url), 'utf8')).join('\n');
const names = ['RemoteUploadProbe','RemoteDownloadProbe','UploadProgressEvent','DownloadProgressEvent','UploadRetryEvent','DownloadRetryEvent','RemoteDirEntry','RemoteDirListing','TransferFailure','UploadCheckpoint','DownloadCheckpoint'];
// Compare both sides of the actual wire contract, so renaming or changing field optionality cannot silently drift.
for (const name of names) test(`Rust/TypeScript wire fields agree: ${name}`, () => {
  const node = source.statements.find(n => ts.isInterfaceDeclaration(n) && n.name.text === name);
  const rust = rustSources.match(new RegExp(`struct ${name} \\{([\\s\\S]*?)\\n\\}`))?.[1];
  assert.ok(node && rust, 'both wire definitions must exist');
  const rustFields = [...rust.matchAll(/^\s*(?:pub )?(\w+): (.+),$/gm)].map(([,name,type]) => ({name,type,optional:type.startsWith('Option<')}));
  const tsFields = node.members.map(m => ({ name:m.name.getText(source), node:m.type, type:m.type.getText(source), optional:!!m.questionToken }));
  assert.deepEqual(tsFields.map(f=>f.name).sort(), rustFields.map(f=>f.name).sort());
  for (const field of rustFields) {
    const target = tsFields.find(f=>f.name === field.name);
    assert.equal(target.optional || target.type.includes('null'), field.optional, field.name);
    const primitive = field.type.replace(/^Option<(.*)>$/, '$1');
    const expected = /^(u64|u32|i64)$/.test(primitive) ? 'number' : primitive === 'bool' ? 'boolean' : ['String', "&'static str"].includes(primitive) ? 'string' : null;
    // Probe actions use a closed union of string literals on the TypeScript side.
    const stringUnion = expected === 'string' && ts.isUnionTypeNode(target.node)
      && target.node.types.every(t => ts.isLiteralTypeNode(t) && ts.isStringLiteral(t.literal));
    if (expected) assert.ok(stringUnion || target.type.includes(expected), `${name}.${field.name}`);
  }
});
