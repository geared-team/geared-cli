const {execFileSync} = require('node:child_process')
const {parseConventionalCommits} = require('release-please/build/src/commit')
const {Version} = require('release-please/build/src/version')
const {DefaultVersioningStrategy} = require('release-please/build/src/versioning-strategies/default')

const git = (...args) => execFileSync('git', args, {encoding: 'utf8'})
const tag = git('describe', '--tags', '--match', 'v[0-9]*', '--abbrev=0').trim()
const history = git('log', '--no-merges', '-z', '--format=%H%n%B', tag + '..HEAD')
const commits = history.split('\0').filter(Boolean).map(entry => ({
  sha: entry.slice(0, 40), message: entry.slice(41)
}))
const changes = parseConventionalCommits(commits).filter(commit =>
  commit.breaking || ['feat', 'fix', 'perf'].includes(commit.type.toLowerCase())
)
if (changes.length) {
  const strategy = new DefaultVersioningStrategy({bumpMinorPreMajor: true})
  const next = strategy.bump(Version.parse(tag.slice(1)), changes)
  require('node:fs').appendFileSync(process.env.GITHUB_OUTPUT, 'version=' + next + '\n')
}
