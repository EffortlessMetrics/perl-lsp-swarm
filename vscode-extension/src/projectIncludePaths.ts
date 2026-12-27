import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  DEFAULT_INCLUDE_PATHS,
  machineScopedExternalIncludePaths,
} from './languageClientConfiguration';

/**
 * The directories a script or test of `resource` needs in `@INC`: the include
 * paths the editor already uses to find modules, limited to those that exist.
 *
 * Without them a project with the usual `lib/` and `t/` folders opens cleanly
 * and then fails every test with "Can't locate ... in @INC".
 */
export function projectIncludePaths(resource: vscode.Uri): string[] {
  const config = vscode.workspace.getConfiguration('perl-lsp', resource);
  const configured = config.get<unknown>('includePaths', DEFAULT_INCLUDE_PATHS);
  const root = vscode.workspace.getWorkspaceFolder(resource)?.uri.fsPath;

  const directories: string[] = [];
  if (root && Array.isArray(configured)) {
    for (const entry of configured) {
      if (typeof entry !== 'string' || entry.trim() === '' || path.isAbsolute(entry.trim())) {
        continue;
      }
      const directory = path.resolve(root, entry.trim());
      // The server ignores workspace entries that leave the folder; so does this.
      const relative = path.relative(root, directory);
      if (relative !== '' && relative.split(path.sep)[0] !== '..' && !path.isAbsolute(relative)) {
        directories.push(directory);
      }
    }
  }
  directories.push(...machineScopedExternalIncludePaths(config));

  return [...new Set(directories)].filter((directory) => isDirectory(directory));
}

/** The same directories as `-I` arguments for `perl` or `prove`. */
export function projectIncludeArgs(resource: vscode.Uri): string[] {
  return projectIncludePaths(resource).flatMap((directory) => ['-I', directory]);
}

function isDirectory(candidate: string): boolean {
  try {
    return fs.statSync(candidate).isDirectory();
  } catch {
    return false;
  }
}
