# Example seed

A neutral seed directory for `HUB_SEED_DIR` (step 2.6 of the factory plan): the same set of files an install seed
has, with example data only. The hub tests read it (`services/hub/src/seed.rs` and the module tests), the local
AppHost run seeds from it, and a new install can start from it.

- `people.toml`: people, `graph.import_people`;
- `components.toml`: components, `graph.import_components`;
- `scopes.toml`: plan scopes, `plan.import_scopes`;
- `repositories.toml`: registry of document repositories, `public.import_document_repositories`;
- `delivery.json` (optional): repository and pull request references for the delivery graph. Use repository names
  in `owner/repo` form and GitHub pull request numbers. `issues` holds canonical Jira issue URLs, and `replit_tasks`
  holds verified task IDs or URLs. Both lists may be empty when a source has no verified link. `project` is optional:
  repository membership is an `in_project` graph edge that writers connect and disconnect through the graph. With a
  project slug, the seed places only a repository that never had an `in_project` edge, live or closed, so it never
  recreates a membership closed or moved through the graph. Changing `project` later does not move a repository;
- `ontology.json` (optional): installation property definitions, the `properties` section of `applyOntology`, for
  example `project.code` and `project.url`. `hub migrate` applies it as the schema owner; a repeat adds nothing,
  a conflicting type fails the migration Job (docs/configuration.md, "Declaring installation properties in the seed").
- `tickets/*.jsonl` (optional): tickets of an outside tracker keyed by their external key `legacy_id`, in ascending
  file name order, `graph.import_tickets`. One JSON object per line: `legacy_id`, `project` and `summary` are
  required; `body` (markdown, best with the canonical external URL), `status` (`open`, `doing`, `done`,
  `cancelled`), `priority` (`p0` to `p3`), `tags` and `url` (appended to the body when the body lacks it) are
  optional. A new key creates a ticket and the hub assigns its code; a known key updates only the fields that differ,
  and a field the row leaves out keeps its value in the hub. The seed owns every field a row carries: a hub edit to
  such a field (closing the ticket, say) is set back on the next start, so leave out of the row the fields people
  change in the hub. Actor `seed:tickets`. An install that syncs a tracker (`tracker.toml`) must not seed that
  tracker's project here: the seed would set the synced fields back on every start;
- `tracker.toml` (optional, not in this example): the tracker sync, docs/configuration.md "Tracker sync";
- `links/*.jsonl`: ticket links in ascending file name order, `graph.import_links`. An end (`src`, `dst`) is a hub
  code or the `legacy_id` of a seeded ticket. An end that is the code of one ticket and the `legacy_id` of another
  (an issue number such as `12`) is skipped with reason `ambiguous_src` or `ambiguous_dst`. `rel` is `blocks`,
  `part_of`, `relates_to` or `duplicates`.

The import only adds and updates: a row removed from a file stays in the database. Without the directory, or with
no seed file in it, hub starts without seeds; with `HUB_SEED_REQUIRED=true` it does not start.

For example, `delivery.json` can contain:

```json
{
  "repositories": [{
    "name": "acme/widgets",
    "pull_requests": [{
      "number": 7,
      "issues": ["https://acme.atlassian.net/browse/WORK-42"],
      "replit_tasks": []
    }]
  }]
}
```

Read it through MCP with `get_graph` and `view: "delivery"`. The `total`, `offset` and `limit` apply to pull requests.
You can filter by project or repository. Each page includes the matching repositories and all endpoints of its edges.
An edge identifies each endpoint by its kind and key.

`hub.seed.files` in the chart becomes the ConfigMap `hub-seed`, and a ConfigMap holds at most 1 MiB: a large ticket
import (thousands of tickets with bodies) may not fit there.
