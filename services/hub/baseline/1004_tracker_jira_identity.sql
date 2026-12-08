-- Jira's numeric issue ID survives a key or project change. Existing legacy keys are
-- adopted during reconciliation. Keep both columns nullable for other installations.
ALTER TABLE public.tickets
    ADD COLUMN jira_cloud_id text,
    ADD COLUMN jira_issue_id text,
    ADD CONSTRAINT tickets_jira_identity_pair CHECK (
        (jira_cloud_id IS NULL AND jira_issue_id IS NULL)
        OR (jira_cloud_id IS NOT NULL AND jira_issue_id IS NOT NULL
            AND jira_issue_id ~ '^[1-9][0-9]{0,19}$')
    ),
    ADD CONSTRAINT tickets_jira_identity_key UNIQUE (jira_cloud_id, jira_issue_id);
