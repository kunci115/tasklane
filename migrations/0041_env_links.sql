-- A prepared environment may need something to appear inside the developer's checkout (a PHP project's `vendor`
-- directory, which the project's own code requires by a path under its root). `links` lists them:
-- [{"src": "/opt/env/vendor", "dst": "vendor"}], from the image to a path in the checkout.
ALTER TABLE repo_envs ADD COLUMN links jsonb NOT NULL DEFAULT '[]';
