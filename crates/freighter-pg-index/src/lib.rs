use anyhow::Context;
use async_trait::async_trait;
use deadpool_postgres::tokio_postgres::{IsolationLevel, NoTls, Row, Statement};
use deadpool_postgres::{Pool, Runtime};
use freighter_api_types::index::request::{ListQuery, Publish};
use freighter_api_types::index::response::{
    CompletedPublication, CrateVersion, Dependency, ListAll, ListAllCrateEntry,
    ListAllCrateVersion, SearchResults, SearchResultsEntry, SearchResultsMeta,
};
use freighter_api_types::index::{
    CrateVersionExists, IndexError, IndexProvider, IndexResult, SparseEntries,
};
use futures_util::StreamExt;
use metrics::histogram;
use postgres_types::ToSql;
use semver::{Version, VersionReq};
use serde::Deserialize;
use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

pub struct PgIndexProvider {
    pool: Pool,
}

impl PgIndexProvider {
    pub fn new(config: Config) -> IndexResult<Self> {
        let pool = config
            .index_db
            .create_pool(Some(Runtime::Tokio1), NoTls)
            .context("Failed to create db pool")?;

        Ok(Self { pool })
    }

    async fn yank_inner(&self, crate_name: &str, version: &Version, val: bool) -> IndexResult<()> {
        let client = self.pool.get().await.unwrap();

        let statement = client
            .prepare_cached(include_str!("../sql/set-yank.sql"))
            .await
            .context("Failed to prepare yank/unyank statement")?;

        let rows = client
            .query(&statement, &[&crate_name, &version.to_string(), &val])
            .await
            .context("Failed to execute yank/unyank query")?;

        assert!(rows.len() <= 1);

        if rows.len() == 1 {
            Ok(())
        } else {
            Err(IndexError::Conflict(
                "Tried to set yank status to an identical status".to_string(),
            ))
        }
    }
}

#[derive(Deserialize)]
pub struct Config {
    pub index_db: deadpool_postgres::Config,
}

#[async_trait]
impl IndexProvider for PgIndexProvider {
    type Config = Config;

    async fn healthcheck(&self) -> anyhow::Result<()> {
        let _ = self.pool.get().await?;
        Ok(())
    }

    async fn get_sparse_entry(&self, crate_name: &str) -> IndexResult<SparseEntries> {
        let client = self.pool.get().await.map_err(anyhow::Error::from)?;

        // prepare these at once to take advantage of pipelining
        let (existential_statement, versions_statement, features_statement, dependencies_statement) =
            tokio::try_join!(
                client.prepare_cached(include_str!("../sql/sparse-index/get-crate.sql")),
                client.prepare_cached(include_str!("../sql/sparse-index/get-versions.sql")),
                client.prepare_cached(include_str!("../sql/sparse-index/get-features.sql")),
                client.prepare_cached(include_str!("../sql/sparse-index/get-dependencies.sql"))
            )
            .context("Failed to prepare transaction")?;

        let mut existential_rows = client
            .query(&existential_statement, &[&crate_name])
            .await
            .context("Failed to query for crate existence")?;

        assert!(existential_rows.len() < 2);

        #[allow(clippy::single_match_else)]
        match existential_rows.pop() {
            Some(crate_row) => {
                let id: i32 = crate_row.get("id");

                // this is a major hotpath
                let version_rows = client
                    .query(&versions_statement, &[&id])
                    .await
                    .context("Failed to query versions")?;

                let mut versions = Vec::with_capacity(version_rows.len());

                // drive them all concurrently to improve pipelining
                let mut version_queries = futures_util::stream::FuturesUnordered::new();

                // using a function like this can often make rustc a bit smarter about what it captures and generates
                async fn query_version(
                    version_row: Row,
                    client: &deadpool_postgres::Client,
                    features_statement: &Statement,
                    dependencies_statement: &Statement,
                ) -> anyhow::Result<(Row, Vec<Row>, Vec<Row>)> {
                    let version_id: i32 = version_row.get("id");

                    // this shouldn't be necessary but it is nonetheless
                    let version_id_query = [&version_id as &(dyn ToSql + Sync)];

                    // pipeline the queries here too
                    let (features_row, dependencies_row) = tokio::try_join!(
                        client.query(features_statement, &version_id_query),
                        client.query(dependencies_statement, &version_id_query)
                    )
                    .context("Failed to query features or dependencies for crate")?;

                    Ok((version_row, features_row, dependencies_row))
                }

                for version_row in version_rows {
                    version_queries.push(query_version(
                        version_row,
                        &client,
                        &features_statement,
                        &dependencies_statement,
                    ));
                }

                while let Some(query_res) = version_queries.next().await {
                    let (version_row, feature_rows, dependency_rows) = query_res?;

                    let mut features = HashMap::with_capacity(feature_rows.len());
                    let mut deps = Vec::with_capacity(dependency_rows.len());

                    for feature_row in feature_rows {
                        features.insert(feature_row.get("name"), feature_row.get("values"));
                    }

                    for deps_row in dependency_rows {
                        let registry: Option<String> = deps_row.get("registry");

                        // The db stores the publish form of a renamed dependency: `name` is the
                        // crate and `package` its alias. The index has them the other way around.
                        let name: String = deps_row.get("name");
                        let (name, package) = match deps_row.get("package") {
                            Some(alias) => (alias, Some(name)),
                            None => (name, None),
                        };

                        deps.push(Dependency {
                            name,
                            req: VersionReq::parse(deps_row.get("req"))
                                .context("Failed to parse dependency version req in db")?,
                            features: deps_row.get("features"),
                            optional: deps_row.get("optional"),
                            default_features: deps_row.get("default_features"),
                            target: deps_row.get("target"),
                            kind: deps_row.get("kind"),
                            registry: registry.filter(|x| !x.is_empty()),
                            package,
                        });
                    }

                    let cksum: &str = version_row.get("cksum");

                    versions.push(CrateVersion {
                        cksum: hex::FromHex::from_hex(cksum).context("Bad checksum")?,
                        name: crate_name.to_string(),
                        vers: Version::parse(version_row.get("version"))
                            .context("Failed to parse crate version in db")?,
                        deps,
                        features,
                        yanked: version_row.get("yanked"),
                        links: version_row.get("links"),
                        v: 2,
                        // todo maybe scrap
                        features2: HashMap::new(),
                    });
                }

                Ok(SparseEntries {
                    entries: versions,
                    last_modified: None,
                })
            }
            None => {
                tracing::warn!("Returning 404 for crate index");
                Err(IndexError::NotFound)
            }
        }
    }

    async fn confirm_existence(
        &self,
        crate_name: &str,
        version: &Version,
    ) -> IndexResult<CrateVersionExists> {
        let client = self.pool.get().await.unwrap();

        let statement = client
            .prepare_cached(include_str!("../sql/confirm-existence.sql"))
            .await
            .context("Failed to prepare confirm existence statement")?;

        let rows: Vec<Row> = client
            .query(&statement, &[&crate_name, &version.to_string()])
            .await
            .context("Failed to execute existential confirmation query")?;

        if let Some(row) = rows.first() {
            let cksum: &str = row.get("cksum");
            Ok(CrateVersionExists {
                yanked: row.get("yanked"),
                tarball_checksum: hex::FromHex::from_hex(cksum).context("Bad checksum")?,
            })
        } else {
            Err(IndexError::NotFound)
        }
    }

    async fn yank_crate(&self, crate_name: &str, version: &Version) -> IndexResult<()> {
        self.yank_inner(crate_name, version, true).await
    }

    async fn unyank_crate(&self, crate_name: &str, version: &Version) -> IndexResult<()> {
        self.yank_inner(crate_name, version, false).await
    }

    async fn search(&self, query_string: &str, limit: usize) -> IndexResult<SearchResults> {
        let client = self.pool.get().await.unwrap();

        let statement = client
            .prepare_cached(include_str!("../sql/search.sql"))
            .await
            .context("Failed to prepare search statement")?;

        let mut rows: Vec<Row> = client
            .query(&statement, &[&query_string])
            .await
            .context("Failed to execute search query")?;

        // return the client immediately to the pool in case sorting takes longer than we'd like
        drop(client);

        // we can't scale the DB as easily as we can this server, so let's sort in here
        // warning: may be expensive!
        //
        // sort first by version in descending order, then by name alphabetically
        rows.sort_unstable_by(|a, b| {
            match a.get::<_, i64>("count").cmp(&b.get::<_, i64>("count")) {
                Ordering::Less => Ordering::Greater,
                Ordering::Equal => a.get::<_, String>("name").cmp(&b.get::<_, String>("name")),
                Ordering::Greater => Ordering::Less,
            }
        });

        let total = rows.len();

        // also might be expensive
        let crates = rows.iter().take(limit).map(search_row_to_entry).collect();

        let meta = SearchResultsMeta { total };

        Ok(SearchResults { crates, meta })
    }

    // this one has a lot of optimization headroom, and is thus perfect for experiments
    // sadly it does not matter, as this will never be as slow for the user as compiling the crate
    #[allow(clippy::too_many_lines)]
    async fn publish(
        &self,
        version: &Publish,
        tarball_checksum: [u8; 32],
        end_step: Pin<&mut (dyn Future<Output = IndexResult<()>> + Send)>,
    ) -> IndexResult<CompletedPublication> {
        let startup_timer = Instant::now();

        let mut client = self
            .pool
            .get()
            .await
            .context("Failed to get client from pool")?;

        let transaction = client
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await
            .context("Failed to create publication transaction")?;

        let (
            get_or_insert_crate_statement,
            insert_version_statement,
            insert_dependency_statement,
            insert_features_statement,
            update_crate_statement,
            get_crate_keywords_statement,
            get_crate_categories_statement,
            insert_keyword_statement,
            insert_category_statement,
            insert_crate_keyword_statement,
            insert_crate_category_statement,
            remove_crate_keyword_statement,
            remove_crate_category_statement,
        ) = tokio::try_join!(
            transaction.prepare_cached(include_str!("../sql/publish/get-or-insert-crate.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-version.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-dependency.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-features.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/update-crate.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/get-crate-keywords.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/get-crate-categories.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-keyword.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-category.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-crate-keyword.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/insert-crate-category.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/remove-crate-keyword.sql")),
            transaction.prepare_cached(include_str!("../sql/publish/remove-crate-category.sql")),
        )
        .context("Failed to prepare statements for publish transaction")?;

        histogram!(
            "freighter_publish_component_duration_seconds",
            "component" => "startup"
        )
        .record(startup_timer.elapsed());

        let crate_timer = Instant::now();

        let crate_row = transaction
            .query_one(&get_or_insert_crate_statement, &[&version.name])
            .await
            .context("Crate get or insert failed")?;

        let crate_id: i32 = crate_row.get("id");

        // postgres will replace the whole row anyways, so lets just be slightly more convenient
        if version.description != crate_row.get("description")
            || version.documentation != crate_row.get("documentation")
            || version.homepage != crate_row.get("homepage")
            || version.repository != crate_row.get("repository")
        {
            transaction
                .query(
                    &update_crate_statement,
                    &[
                        &crate_id,
                        &version.description,
                        &version.documentation,
                        &version.homepage,
                        &version.repository,
                    ],
                )
                .await
                .context("Failed to update crate with new information")?;
        }

        histogram!(
            "publish_component_duration_seconds",
            "component" => "crate"
        )
        .record(crate_timer.elapsed());

        let get_keycat_timer = Instant::now();

        let crate_keywords = transaction
            .query(&get_crate_keywords_statement, &[&crate_id])
            .await
            .context("Failed to fetch crate keywords")?
            .iter()
            .map(|x| x.get("name"))
            .collect::<Vec<String>>();

        let crate_categories = transaction
            .query(&get_crate_categories_statement, &[&crate_id])
            .await
            .context("Failed to fetch crate categories")?
            .iter()
            .map(|x| x.get("name"))
            .collect::<Vec<String>>();

        histogram!(
            "publish_component_duration_seconds",
            "component" => "get_keycat"
        )
        .record(get_keycat_timer.elapsed());

        // add missing keywords and categories

        let add_to_keycat_timer = Instant::now();

        for k in &version.keywords {
            if !crate_keywords.contains(k) {
                let keyword_id: i32 = transaction
                    .query_one(&insert_keyword_statement, &[k])
                    .await
                    .context("Failed to insert keyword")?
                    .get("id");

                transaction
                    .query(&insert_crate_keyword_statement, &[&crate_id, &keyword_id])
                    .await
                    .context("Failed to insert crate_keyword")?;
            }
        }

        for c in &version.categories {
            if !crate_categories.contains(c) {
                let category_id: i32 = transaction
                    .query_one(&insert_category_statement, &[c])
                    .await
                    .context("Failed to insert category")?
                    .get("id");

                transaction
                    .query(&insert_crate_category_statement, &[&crate_id, &category_id])
                    .await
                    .context("Failed to insert crate_category")?;
            }
        }

        histogram!(
            "publish_component_duration_seconds",
            "component" => "add_to_keycat"
        )
        .record(add_to_keycat_timer.elapsed());

        // prune unneeded keywords and categories

        let prune_keycat_timer = Instant::now();

        for k in &crate_keywords {
            if !version.keywords.contains(k) {
                transaction
                    .query(&remove_crate_keyword_statement, &[&crate_id, k])
                    .await
                    .context("Failed to remove crate_keyword")?;
            }
        }

        for c in &crate_categories {
            if !version.categories.contains(c) {
                transaction
                    .query(&remove_crate_category_statement, &[&crate_id, c])
                    .await
                    .context("Failed to remove crate_category")?;
            }
        }

        histogram!(
            "publish_component_duration_seconds",
            "component" => "prune_keycat"
        )
        .record(prune_keycat_timer.elapsed());

        let insert_version_timer = Instant::now();
        let checksum_hex = hex::encode(tarball_checksum);

        let insert_version_row = transaction
            .query_one(
                &insert_version_statement,
                &[
                    &crate_id,
                    &version.vers.to_string(),
                    &checksum_hex,
                    &false,
                    &version.links,
                ],
            )
            .await
            .map_err(|_| IndexError::Conflict("Failed to insert version".to_owned()))?;

        histogram!(
            "publish_component_duration_seconds",
            "component" => "insert_version"
        )
        .record(insert_version_timer.elapsed());

        let insert_dependencies_timer = Instant::now();

        let version_id: i32 = insert_version_row.get("id");

        for dependency in &version.deps {
            transaction
                .query_one(
                    &insert_dependency_statement,
                    &[
                        &dependency.name,
                        &dependency.registry.as_ref().unwrap_or(&String::new()),
                        &version_id,
                        &dependency.version_req.to_string(),
                        &dependency.features,
                        &dependency.optional,
                        &dependency.default_features,
                        &dependency.target,
                        &dependency.kind,
                        &dependency.explicit_name_in_toml,
                    ],
                )
                .await
                .context("Failed to insert dependency")?;
        }

        histogram!(
            "publish_component_duration_seconds",
            "component" => "insert_dependencies"
        )
        .record(insert_dependencies_timer.elapsed());

        let insert_features_timer = Instant::now();

        for feature in &version.features {
            transaction
                .query_one(
                    &insert_features_statement,
                    &[&version_id, &feature.0, &feature.1],
                )
                .await
                .context("Failed to insert feature")?;
        }

        histogram!(
            "publish_component_duration_seconds",
            "component" => "insert_features"
        )
        .record(insert_features_timer.elapsed());

        let end_step_timer = Instant::now();

        end_step
            .await
            .context("Failed to execute end step in index upload transaction")?;

        histogram!(
            "publish_component_duration_seconds",
            "component" => "end_step"
        )
        .record(end_step_timer.elapsed());

        let commit_timer = Instant::now();

        transaction
            .commit()
            .await
            .context("Failed to commit transaction")?;

        histogram!(
            "publish_component_duration_seconds",
            "component" => "commit"
        )
        .record(commit_timer.elapsed());

        Ok(CompletedPublication { warnings: None })
    }

    async fn list(&self, pagination: &ListQuery) -> IndexResult<ListAll> {
        let client = self.pool.get().await.unwrap();

        let statement = client
            .prepare_cached(include_str!("../sql/list.sql"))
            .await
            .context("Failed to prepare search statement")?;

        let mut rows: Vec<Row> = client
            .query(&statement, &[])
            .await
            .context("Failed to execute search query")?;

        // return the client immediately to the pool in case sorting takes longer than we'd like
        drop(client);

        // we can't scale the DB as easily as we can this server, so let's sort in here
        // warning: may be expensive!
        rows.sort_unstable_by_key(|r| r.get::<_, String>("name"));

        let crates = if let ListQuery {
            per_page: Some(per_page),
            page,
        } = pagination
        {
            rows.chunks(*per_page)
                .nth(page.unwrap_or_default())
                .unwrap_or(&[])
                .iter()
                .map(list_row_to_entry)
                .collect()
        } else {
            rows.iter().map(list_row_to_entry).collect()
        };

        let list_all = ListAll { results: crates };

        Ok(list_all)
    }
}

fn list_row_to_entry(row: &Row) -> ListAllCrateEntry {
    let versions: Vec<String> = row.get("versions");
    let yanked: Vec<bool> = row.get("yanked");

    // we should never receive 0 versions from our query
    let mut versions: Vec<_> = versions
        .iter()
        .zip(yanked)
        .map(|(version, yanked)| ListAllCrateVersion {
            version: Version::parse(version).unwrap(),
            yanked,
        })
        .collect();
    versions.sort_by_key(|v| Reverse(v.version.clone()));

    ListAllCrateEntry {
        name: row.get("name"),
        versions,
        description: row.try_get("description").unwrap_or_default(),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        homepage: row.get("homepage"),
        repository: row.get("repository"),
        documentation: row.get("documentation"),
        keywords: row.get::<_, Option<Vec<_>>>("keywords").unwrap_or_default(),
        categories: row
            .get::<_, Option<Vec<_>>>("categories")
            .unwrap_or_default(),
    }
}

fn search_row_to_entry(row: &Row) -> SearchResultsEntry {
    let versions: Vec<String> = row.get("versions");

    // we should never receive 0 versions from our query
    let max_version = versions
        .iter()
        .map(|s| Version::parse(s).unwrap())
        .max()
        .unwrap();

    SearchResultsEntry {
        name: row.get("name"),
        max_version,
        description: row.try_get("description").unwrap_or_default(),
    }
}
