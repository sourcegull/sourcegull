DELETE FROM cm_actions WHERE kind = 'apprise';
ALTER TABLE cm_actions DROP CONSTRAINT cm_actions_kind_check;
ALTER TABLE cm_actions ADD CONSTRAINT cm_actions_kind_check
    CHECK (kind IN ('email', 'webhook', 'slack_webhook', 'mattermost_webhook', 'telegram'));
