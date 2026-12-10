import { sign } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';

const github = 'https://api.github.com';
const jira = 'https://api.atlassian.com';
const lookback = 30 * 24 * 60 * 60 * 1000;
const concurrency = 4;
const projectPattern = /^[A-Z][A-Z0-9_]{0,49}$/;
const issuePattern = /(?<![A-Z0-9_])([A-Z][A-Z0-9_]{0,49})-([1-9][0-9]{0,19})(?![A-Z0-9_])/gi;
const uuid = '[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}';
const taskId = `(?:${uuid}|[1-9][0-9]{0,15})`;
const taskIdPattern = new RegExp(`^${taskId}$`, 'i');
const taskPhrase = new RegExp(`\\bReplit[ -]Task(?:[ -]Id)?[ \\t:#]*\x60?(${taskId})(?![\\w-])`, 'gi');
const taskBranch = new RegExp(`^replit/task[-/](${taskId})(?:[-/]|$)`, 'i');
const urlPattern = /https?:\/\/[^\s<>"'`]+/gi;

function parseConfig(config) {
  // The project is optional: repository membership belongs to the graph.
  if (!config || (config.project !== undefined &&
      (typeof config.project !== 'string' || !/^[a-z0-9][a-z0-9-]{0,39}$/.test(config.project))) ||
      !Array.isArray(config.repositories) || !config.repositories.length || config.repositories.length > 500 ||
      !config.repositories.every(repo => typeof repo === 'string' && /^[a-z\d][a-z\d-]{0,38}\/(?!\.{1,2}$)[a-z\d_.-]{1,100}$/i.test(repo)) ||
      ![config.github_app_id, config.github_installation_id].every(id => Number.isSafeInteger(id) && id > 0) ||
      !config.jira_sites || typeof config.jira_sites !== 'object' || Array.isArray(config.jira_sites)) {
    throw new Error('Invalid delivery configuration');
  }
  const names = config.repositories.map(repo => repo.toLowerCase());
  if (new Set(names).size !== names.length || new Set(names.map(repo => repo.split('/')[0])).size !== 1) {
    throw new Error('Invalid delivery configuration');
  }
  const siteByProject = new Map();
  for (const [site, settings] of Object.entries(config.jira_sites)) {
    if (!/^[a-z\d][a-z\d-]*\.atlassian\.net$/.test(site) ||
        typeof settings?.cloud_id !== 'string' || !new RegExp(`^${uuid}$`, 'i').test(settings.cloud_id) ||
        !Array.isArray(settings.projects) || !settings.projects.length) {
      throw new Error('Invalid delivery configuration');
    }
    for (const project of settings.projects) {
      if (typeof project !== 'string' || !projectPattern.test(project) || siteByProject.has(project)) {
        throw new Error('Invalid delivery configuration');
      }
      siteByProject.set(project, site);
    }
  }
  if (!siteByProject.size) throw new Error('Invalid delivery configuration');
  return siteByProject;
}

async function request(fetchImpl, url, stage, { token, method = 'GET', body, headers = {} } = {}) {
  const response = await fetchImpl(new URL(url), {
    method, redirect: 'error', signal: AbortSignal.timeout(30000),
    headers: { accept: 'application/json', ...(token && { authorization: `Bearer ${token}` }),
      ...(body && { 'content-type': 'application/json' }), ...headers },
    body,
  });
  if (!response.ok) throw new Error(`${stage} failed (HTTP ${response.status})`);
  return response;
}

function pacedGitHub(fetchImpl, wait) {
  let next = 0;
  return async (url, options) => {
    const now = performance.now();
    const start = Math.max(now, next);
    next = start + 125;
    if (start > now) await wait(start - now);
    return fetchImpl(url, options);
  };
}

function githubAppJwt(privateKey, appId, now) {
  const encode = value => Buffer.from(JSON.stringify(value)).toString('base64url');
  const seconds = Math.floor(now.getTime() / 1000);
  const jwt = `${encode({ alg: 'RS256', typ: 'JWT' })}.${encode({ iss: String(appId), iat: seconds - 60, exp: seconds + 540 })}`;
  return `${jwt}.${sign('RSA-SHA256', Buffer.from(jwt), privateKey).toString('base64url')}`;
}

async function* githubPages(fetchImpl, token, endpoint, stage, query = {}) {
  for (let page = 1; page <= 100; page += 1) {
    const params = new URLSearchParams({ ...query, per_page: '100', page: String(page) });
    const response = await request(fetchImpl, `${github}${endpoint}?${params}`, stage, { token });
    const rows = await response.json();
    if (!Array.isArray(rows)) throw new Error(`Invalid ${stage} response`);
    yield rows;
    if (!/;\s*rel="next"/.test(response.headers.get('link') ?? '')) return;
  }
  throw new Error(`${stage} pagination limit reached`);
}

async function pullRequests(fetchImpl, token, repo, cutoff) {
  const pulls = new Map();
  for (const state of ['open', 'closed']) {
    for await (const rows of githubPages(fetchImpl, token, `/repos/${repo}/pulls`, 'GitHub pull requests',
      { state, sort: 'updated', direction: 'desc' })) {
      for (const pr of rows) {
        if (!Number.isSafeInteger(pr?.number) || pr.number <= 0 || pr.number >= 2 ** 32 ||
            !Number.isFinite(Date.parse(pr.updated_at)) || !(pr.merged_at === null || Number.isFinite(Date.parse(pr.merged_at))) ||
            typeof pr.title !== 'string' || !(pr.body === null || typeof pr.body === 'string') || typeof pr.head?.ref !== 'string') {
          throw new Error('Invalid GitHub pull requests response');
        }
        if (state === 'open' || Date.parse(pr.merged_at) >= cutoff) pulls.set(pr.number, pr);
      }
      if (state === 'closed' && rows.length && Date.parse(rows.at(-1).updated_at) < cutoff) break;
    }
  }
  return [...pulls.values()].sort((a, b) => a.number - b.number);
}

function references(text, branch, siteByProject) {
  const issues = new Set();
  const tasks = new Set();
  const branchTask = taskBranch.exec(branch);
  if (branchTask) tasks.add(branchTask[1].toLowerCase());
  const bare = text.replace(urlPattern, raw => {
    const url = URL.parse(raw.replace(/[).,;\]}]+$/, ''));
    if (url?.protocol !== 'https:' || url.username || url.password || url.port) return ' ';
    const browse = /^\/browse\/([A-Z][A-Z0-9_]{0,49})-([1-9][0-9]{0,19})\/?$/i.exec(url.pathname);
    if (browse && siteByProject.get(browse[1].toUpperCase()) === url.hostname) {
      issues.add(`${browse[1].toUpperCase()}-${browse[2]}`);
    }
    if (url.hostname === 'replit.com') {
      const task = /\/tasks\/([^/]+)\/?$/.exec(url.pathname)?.[1] ?? url.searchParams.get('taskId');
      if (taskIdPattern.test(task ?? '')) tasks.add(task.toLowerCase());
    }
    return ' ';
  });
  for (const [, project, number] of bare.matchAll(issuePattern)) {
    const key = project.toUpperCase();
    if (siteByProject.has(key)) issues.add(`${key}-${number}`);
  }
  for (const [, task] of bare.matchAll(taskPhrase)) tasks.add(task.toLowerCase());
  return { issues: [...issues].sort(), replit_tasks: [...tasks].sort() };
}

async function pullReferences(fetchImpl, token, repo, pr, siteByProject) {
  const text = [pr.title, pr.body, pr.head.ref];
  // shortcut: the pull-request commit API caps results at 250, add Contents read only if longer PRs require the complete list.
  for await (const commits of githubPages(fetchImpl, token, `/repos/${repo}/pulls/${pr.number}/commits`, 'GitHub commits')) {
    for (const item of commits) {
      if (typeof item?.commit?.message !== 'string') throw new Error('Invalid GitHub commits response');
      text.push(item.commit.message);
    }
  }
  for await (const comments of githubPages(fetchImpl, token, `/repos/${repo}/issues/${pr.number}/comments`, 'GitHub comments')) {
    for (const item of comments) {
      if (typeof item?.body !== 'string') throw new Error('Invalid GitHub comments response');
      if (item.user?.type === 'User') text.push(item.body);
    }
  }
  return { number: pr.number, ...references(text.join('\n'), pr.head.ref, siteByProject) };
}

async function verifyIssues(fetchImpl, config, siteByProject, candidates, clientId, clientSecret) {
  const verified = new Map();
  if (!candidates.size) return verified;
  const response = await request(fetchImpl, 'https://auth.atlassian.com/oauth/token', 'Jira token', {
    method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({ client_id: clientId, client_secret: clientSecret, grant_type: 'client_credentials' }),
  });
  const { access_token: token } = await response.json();
  if (typeof token !== 'string' || !token) throw new Error('Invalid Jira token response');
  for (const [site, settings] of Object.entries(config.jira_sites)) {
    const keys = [...candidates].filter(key => siteByProject.get(key.split('-')[0]) === site).sort();
    for (let i = 0; i < keys.length; i += 100) {
      const batch = keys.slice(i, i + 100);
      const response = await request(fetchImpl, `${jira}/ex/jira/${settings.cloud_id}/rest/api/3/issue/bulkfetch`, 'Jira issues', {
        token, method: 'POST', body: JSON.stringify({ issueIdsOrKeys: batch, fields: ['project'] }),
      });
      const { issues, issueErrors = [] } = (await response.json()) ?? {};
      if (!Array.isArray(issues) || !Array.isArray(issueErrors) ||
          issues.some(issue => typeof issue?.key !== 'string')) throw new Error('Invalid Jira issues response');
      // Jira omits missing and invisible keys. This list contains retryable item failures and payload limits.
      if (issueErrors.length) throw new Error('Jira issues returned retryable errors');
      const found = new Set(issues.map(issue => issue.key));
      for (const key of batch) if (found.has(key)) verified.set(key, `https://${site}/browse/${key}`);
    }
  }
  return verified;
}

export async function runDeliverySync({ config, privateKey, jiraClientId, jiraClientSecret, secret,
  hubHttp = 'http://hub-service:8000', fetchImpl = fetch, now = new Date(), waitForGitHub = sleep }) {
  const siteByProject = parseConfig(config);
  const hub = URL.parse(hubHttp);
  if (!hub || !['http:', 'https:'].includes(hub.protocol) || hub.username || hub.password ||
      hub.pathname !== '/' || hub.search || hub.hash) throw new Error('Invalid delivery Hub origin');
  if (![jiraClientId, jiraClientSecret].every(value => typeof value === 'string' && value) ||
      typeof secret !== 'string' || secret.length < 32) throw new Error('Invalid delivery credentials');

  const githubFetch = pacedGitHub(fetchImpl, waitForGitHub);
  const response = await request(githubFetch, `${github}/app/installations/${config.github_installation_id}/access_tokens`, 'GitHub token', {
    token: githubAppJwt(privateKey, config.github_app_id, now), method: 'POST',
    body: JSON.stringify({ repositories: config.repositories.map(name => name.split('/')[1]), permissions: { pull_requests: 'read' } }),
  });
  const { token } = await response.json();
  if (typeof token !== 'string' || !token) throw new Error('Invalid GitHub token response');

  const repositories = [];
  for (const name of config.repositories) {
    const rows = await pullRequests(githubFetch, token, name, now.getTime() - lookback);
    const pull_requests = [];
    for (let i = 0; i < rows.length; i += concurrency) {
      pull_requests.push(...await Promise.all(rows.slice(i, i + concurrency)
        .map(pr => pullReferences(githubFetch, token, name, pr, siteByProject))));
    }
    repositories.push({ name, pull_requests });
  }
  const allPulls = repositories.flatMap(repo => repo.pull_requests);
  const candidates = new Set(allPulls.flatMap(pr => pr.issues));
  const verified = await verifyIssues(fetchImpl, config, siteByProject, candidates, jiraClientId, jiraClientSecret);
  for (const pr of allPulls) pr.issues = pr.issues.flatMap(key => verified.has(key) ? [verified.get(key)] : []);
  await request(fetchImpl, new URL('/api/delivery-graph/import', hub), 'Hub import', {
    token: secret, method: 'POST', headers: { 'x-hub-caller': 'hub-delivery' },
    body: JSON.stringify({ ...(config.project !== undefined && { project: config.project }), repositories }),
  });
  return { repositories: repositories.length, pull_requests: allPulls.length,
    jira_links: allPulls.reduce((sum, pr) => sum + pr.issues.length, 0),
    replit_links: allPulls.reduce((sum, pr) => sum + pr.replit_tasks.length, 0), unverified_jira_keys: candidates.size - verified.size };
}

async function main() {
  const [config, privateKey, jiraClientId, jiraClientSecret, secret] = await Promise.all([
    'DELIVERY_CONFIG_FILE', 'DELIVERY_GITHUB_PRIVATE_KEY_FILE', 'DELIVERY_JIRA_CLIENT_ID_FILE',
    'DELIVERY_JIRA_CLIENT_SECRET_FILE', 'HUB_CALLER_SECRET_FILE',
  ].map(async name => (await readFile(process.env[name], 'utf8')).trim()));
  const counts = await runDeliverySync({ config: JSON.parse(config), privateKey, jiraClientId, jiraClientSecret, secret,
    hubHttp: process.env.HUB_HTTP });
  console.log(JSON.stringify({ event: 'delivery_sync', ...counts }));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch(error => {
    const safe = /^(?:(?:GitHub (?:token|pull requests|commits|comments)|Jira (?:token|issues)|Hub import) failed \(HTTP \d{3}\)|Jira issues returned retryable errors|Invalid delivery (?:configuration|Hub origin|credentials))$/.exec(error?.message ?? '');
    console.error(safe?.[0] ?? 'Delivery sync failed; check the declared sources, credentials and Hub configuration.');
    process.exitCode = 1;
  });
}
