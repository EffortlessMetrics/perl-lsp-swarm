import * as assert from 'assert';
import { definitionTargets } from './installedJourneySupport';
import { EVERYDAY_SCRIPT, EverydayProject, projectReady } from './everydayProject';
import type { ReceiptValue } from './journeySupport';

/**
 * `definition` (#17126): going to a definition straight after an edit uses the edited text, both
 * within the file and from it into a file that did not change.
 */
suite('Installed definition after an edit', function () {
  this.timeout(180_000);

  test('follows a declaration that the edit moved', async () => {
    const project = await EverydayProject.open();
    const observations: ReceiptValue[] = [];
    let passed = false;
    try {
      await projectReady(project.api);
      // A stale or refused answer depends on timing, so a few edits can pass by luck.
      for (const added of [0, 3, 1, 5, 2, 7, 4, 6, 1, 3, 8, 2]) {
        const script = EVERYDAY_SCRIPT.replace(
          'my $basket',
          `${'# a comment\n'.repeat(added)}my $basket`,
        );
        if (added > 0) await project.edit(script);
        const sameFile = await definitionTargets(
          project.document.uri,
          project.positionAfter('print $tot'),
        );
        assert.deepEqual(sameFile, [`everyday.pl:${6 + added}:3-9`]);
        const [otherFile] = await definitionTargets(
          project.document.uri,
          project.positionAfter('::total_pr'),
        );
        assert.match(otherFile ?? 'no target', /^Basket\.pm:6:/);
        observations.push({ lines_added: added, same_file: sameFile, other_file: otherFile });
      }
      passed = true;
    } finally {
      await project.close(passed, observations);
    }
  });
});
