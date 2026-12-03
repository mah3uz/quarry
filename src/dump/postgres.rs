use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io::Write;

use tokio_postgres::types::{ToSql, Type};

use super::{DumpOptions, DumpSummary, OnProgress};
use crate::conn::url::ConnSpec;
use crate::db::postgres::PgConn;
use crate::db::{Backend, DbError, DbResult, quote_literal};

const PROGRESS_ROWS: u64 = 10_000;

const PREAMBLE: &str = "\
-- Not included: ownership, privileges, roles, publications, subscriptions, large objects, and object kinds
-- other than schemas, extensions, enum/domain/composite/range types, sequences, functions, procedures,
-- aggregates, tables, views, materialized views, constraints, indexes, triggers, rules, policies and comments.

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

";

/// An empty search_path makes the server schema-qualify every name it prints; the rest pin the COPY
/// text format whatever the session defaults were.
const SESSION: &[&str] = &[
    "SELECT pg_catalog.set_config('search_path', '', false)",
    "SET client_encoding = 'UTF8'",
    "SET DateStyle = ISO",
    "SET IntervalStyle = postgres",
    "SET extra_float_digits = 3",
    "SET bytea_output = hex",
    "SET statement_timeout = 0",
    "SET idle_in_transaction_session_timeout = 0",
    "SET row_security = off",
    "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
];

const USER_NS: &str =
    "n.nspname <> 'information_schema' AND n.nspname !~ '^pg_' AND has_schema_privilege(n.oid, 'USAGE')";

const SEQ_OPTIONS: &str = "' START WITH ' || s.seqstart || ' INCREMENT BY ' || s.seqincrement || ' MINVALUE ' || s.seqmin \
     || ' MAXVALUE ' || s.seqmax || ' CACHE ' || s.seqcache || CASE WHEN s.seqcycle THEN ' CYCLE' ELSE '' END";

/// Maps sub-objects that pg_depend names to the object that owns them; the flag marks post-data owners
/// (indexes, triggers, policies, rules, constraints other than CHECK).
const OWNERS: &str = "\
SELECT 'pg_rewrite'::regclass::oid, r.oid, 'pg_class'::regclass::oid, r.ev_class, r.rulename <> '_RETURN'
  FROM pg_rewrite r WHERE r.oid >= 16384
UNION ALL SELECT 'pg_attrdef'::regclass::oid, a.oid, 'pg_class'::regclass::oid, a.adrelid, false
  FROM pg_attrdef a WHERE a.oid >= 16384
UNION ALL SELECT 'pg_constraint'::regclass::oid, k.oid,
       CASE WHEN k.contypid <> 0 THEN 'pg_type'::regclass ELSE 'pg_class'::regclass END::oid,
       CASE WHEN k.contypid <> 0 THEN k.contypid ELSE k.conrelid END, k.contypid = 0 AND k.contype NOT IN ('c', 'n')
  FROM pg_constraint k WHERE k.oid >= 16384
UNION ALL SELECT 'pg_type'::regclass::oid, t.oid, 'pg_class'::regclass::oid, t.typrelid, false
  FROM pg_type t WHERE t.typrelid <> 0 AND t.oid >= 16384
UNION ALL SELECT 'pg_type'::regclass::oid, t.typarray, 'pg_type'::regclass::oid, t.oid, false
  FROM pg_type t WHERE t.typarray <> 0 AND t.oid >= 16384
UNION ALL SELECT 'pg_class'::regclass::oid, c.oid, 'pg_type'::regclass::oid, c.reltype, false
  FROM pg_class c WHERE c.relkind = 'c' AND c.oid >= 16384
UNION ALL SELECT 'pg_class'::regclass::oid, i.indexrelid, 'pg_class'::regclass::oid, i.indrelid, true
  FROM pg_index i WHERE i.indexrelid >= 16384
UNION ALL SELECT 'pg_trigger'::regclass::oid, g.oid, 'pg_class'::regclass::oid, g.tgrelid, true
  FROM pg_trigger g WHERE g.oid >= 16384
UNION ALL SELECT 'pg_policy'::regclass::oid, p.oid, 'pg_class'::regclass::oid, p.polrelid, true
  FROM pg_policy p WHERE p.oid >= 16384
UNION ALL SELECT d.classid, d.objid, d.refclassid, d.refobjid, false FROM pg_depend d
  WHERE d.objid >= 16384
    AND (d.deptype = 'e' OR (d.deptype = 'i' AND (
         (d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass)
         OR (d.classid IN ('pg_type'::regclass, 'pg_proc'::regclass) AND d.refclassid = 'pg_type'::regclass))))";

/// The fifth column marks a column default or a constraint, which can be split from its table to break a cycle;
/// the sixth a prerequisite that is a constraint.
const DEPENDS: &str = "\
SELECT classid, objid, refclassid, refobjid,
       CASE classid WHEN 'pg_attrdef'::regclass THEN 'd' WHEN 'pg_constraint'::regclass THEN 'k' END,
       refclassid = 'pg_constraint'::regclass
FROM pg_depend WHERE deptype = 'n' AND objid >= 16384 AND refobjid >= 16384";

fn identities_sql() -> String {
    format!(
        "SELECT d.refobjid, d.refobjsubid, quote_ident(n.nspname) || '.' || quote_ident(c.relname),
                'SEQUENCE NAME ' || quote_ident(n.nspname) || '.' || quote_ident(c.relname) || {SEQ_OPTIONS}
         FROM pg_depend d JOIN pg_class c ON c.oid = d.objid JOIN pg_namespace n ON n.oid = c.relnamespace
              JOIN pg_sequence s ON s.seqrelid = c.oid
         WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'i'"
    )
}

/// From Postgres 18 a NOT NULL is a named constraint (`CONSTRAINTS`), so the column flag covers older servers only.
fn columns_sql(version: i32) -> String {
    let compression =
        if version >= 140000 { "CASE a.attcompression WHEN 'p' THEN 'pglz' WHEN 'l' THEN 'lz4' END" } else { "NULL" };
    format!(
        "SELECT a.attrelid, a.attnum::int4, quote_ident(a.attname),
                format_type(a.atttypid, a.atttypmod) || {},
                a.attnotnull AND (a.attislocal OR c.relispartition OR NOT EXISTS (
                    SELECT 1 FROM pg_inherits h JOIN pg_attribute pa ON pa.attrelid = h.inhparent AND pa.attname = a.attname
                    WHERE h.inhrelid = a.attrelid AND pa.attnotnull))
                AND NOT EXISTS (SELECT 1 FROM pg_constraint nn WHERE nn.conrelid = a.attrelid AND nn.contype = 'n' AND a.attnum = ANY(nn.conkey)),
                a.attidentity::text, a.attgenerated::text,
                pg_get_expr(d.adbin, d.adrelid), col_description(a.attrelid, a.attnum), a.attislocal OR c.relispartition, d.oid,
                array_remove(ARRAY[
                    CASE WHEN a.attstattarget >= 0 THEN 'SET STATISTICS ' || a.attstattarget END,
                    CASE WHEN a.attstorage <> ty.typstorage THEN 'SET STORAGE '
                        || CASE a.attstorage WHEN 'p' THEN 'PLAIN' WHEN 'e' THEN 'EXTERNAL' WHEN 'm' THEN 'MAIN' ELSE 'EXTENDED' END END,
                    'SET COMPRESSION ' || {compression}], NULL)
         FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_type ty ON ty.oid = a.atttypid
              LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE a.attrelid = ANY($1) AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attrelid, a.attnum",
        collate("a.attcollation", "a.atttypid")
    )
}

const CONSTRAINTS: &str = "\
SELECT k.conrelid, k.contype::text, k.conname::text, quote_ident(k.conname), pg_get_constraintdef(k.oid), k.convalidated,
       k.confrelid, k.conislocal, k.conparentid <> 0, k.oid, obj_description(k.oid, 'pg_constraint')
FROM pg_constraint k WHERE k.conrelid = ANY($1) AND k.contype IN ('c', 'n', 'p', 'u', 'x', 'f')";

fn comment_on(what: &str, comment: &str) -> String {
    format!("coalesce(chr(10) || 'COMMENT ON ' || {what} || ' IS ' || quote_literal({comment}) || ';', '')")
}

fn trigger_state(col: &str) -> String {
    format!("CASE {col} WHEN 'O' THEN 'ENABLE' WHEN 'D' THEN 'DISABLE' WHEN 'R' THEN 'ENABLE REPLICA' WHEN 'A' THEN 'ENABLE ALWAYS' END")
}

/// Post-data objects other than constraints: (relation, rank, name, statement).
fn post_sql() -> String {
    let qc = "quote_ident(n.nspname) || '.' || quote_ident(c.relname)";
    format!(
        "SELECT i.indrelid, 1, c.relname::text, pg_get_indexdef(i.indexrelid) || ';' || {index_comment}
  FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_namespace n ON n.oid = c.relnamespace
  WHERE i.indrelid = ANY($1) AND i.indisvalid AND NOT EXISTS (
    SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid AND k.conrelid = i.indrelid AND k.contype IN ('p', 'u', 'x'))
UNION ALL SELECT ci.indrelid, 2, c.relname::text, 'ALTER INDEX ' || quote_ident(pn.nspname) || '.' || quote_ident(pc.relname)
    || ' ATTACH PARTITION ' || {qc} || ';'
  FROM pg_inherits h JOIN pg_index ci ON ci.indexrelid = h.inhrelid JOIN pg_index pi ON pi.indexrelid = h.inhparent
       JOIN pg_class c ON c.oid = ci.indexrelid JOIN pg_namespace n ON n.oid = c.relnamespace
       JOIN pg_class pc ON pc.oid = pi.indexrelid JOIN pg_namespace pn ON pn.oid = pc.relnamespace
  WHERE ci.indrelid = ANY($1) AND pi.indrelid = ANY($1) AND ci.indisvalid AND pi.indisvalid
UNION ALL SELECT r.ev_class, 4, r.rulename::text, pg_get_ruledef(r.oid) || {rule_comment}
  FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class JOIN pg_namespace n ON n.oid = c.relnamespace
  WHERE r.ev_class = ANY($1) AND r.rulename <> '_RETURN'
UNION ALL SELECT g.tgrelid, 5, g.tgname::text, pg_get_triggerdef(g.oid) || ';' || coalesce(
    chr(10) || 'ALTER TABLE ' || {qc} || ' ' || nullif({state}, 'ENABLE') || ' TRIGGER ' || quote_ident(g.tgname) || ';', '')
    || {trigger_comment}
  FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
  WHERE g.tgrelid = ANY($1) AND NOT g.tgisinternal AND g.tgparentid = 0
UNION ALL SELECT p.polrelid, 8, p.polname::text,
    'CREATE POLICY ' || quote_ident(p.polname) || ' ON ' || {qc}
    || CASE WHEN p.polpermissive THEN '' ELSE ' AS RESTRICTIVE' END
    || ' FOR ' || CASE p.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' ELSE 'ALL' END
    || ' TO ' || CASE WHEN p.polroles = '{{0}}' THEN 'PUBLIC' ELSE array_to_string(ARRAY(
        SELECT quote_ident(o.rolname) FROM pg_roles o WHERE o.oid = ANY(p.polroles) ORDER BY o.rolname), ', ') END
    || coalesce(' USING (' || pg_get_expr(p.polqual, p.polrelid) || ')', '')
    || coalesce(' WITH CHECK (' || pg_get_expr(p.polwithcheck, p.polrelid) || ')', '') || ';' || {policy_comment}
  FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace
  WHERE p.polrelid = ANY($1)
UNION ALL SELECT g.tgrelid, 9, g.tgname::text,
    'ALTER TABLE ONLY ' || {qc} || ' ' || {state} || ' TRIGGER ' || quote_ident(g.tgname) || ';'
  FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
  WHERE g.tgrelid = ANY($1) AND g.tgparentid <> 0 AND (g.tgenabled <> 'O' OR EXISTS (
    WITH RECURSIVE up(id) AS (SELECT g.tgparentid UNION ALL SELECT a.tgparentid FROM pg_trigger a JOIN up ON a.oid = up.id)
    SELECT 1 FROM up JOIN pg_trigger a ON a.oid = up.id WHERE a.tgenabled <> 'O'))
UNION ALL SELECT c.oid, 10, '', 'ALTER TABLE ONLY ' || {qc} || ' REPLICA IDENTITY '
    || CASE c.relreplident WHEN 'f' THEN 'FULL' WHEN 'n' THEN 'NOTHING' ELSE 'USING INDEX ' || quote_ident(ic.relname) END || ';'
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
       LEFT JOIN pg_index ri ON ri.indrelid = c.oid AND ri.indisreplident LEFT JOIN pg_class ic ON ic.oid = ri.indexrelid
  WHERE c.oid = ANY($1) AND c.relkind IN ('r', 'p') AND (c.relreplident IN ('f', 'n') OR (c.relreplident = 'i' AND ic.oid IS NOT NULL))",
        index_comment = comment_on(&format!("'INDEX ' || {qc}"), "obj_description(c.oid, 'pg_class')"),
        rule_comment = comment_on(&format!("'RULE ' || quote_ident(r.rulename) || ' ON ' || {qc}"), "obj_description(r.oid, 'pg_rewrite')"),
        trigger_comment =
            comment_on(&format!("'TRIGGER ' || quote_ident(g.tgname) || ' ON ' || {qc}"), "obj_description(g.oid, 'pg_trigger')"),
        policy_comment =
            comment_on(&format!("'POLICY ' || quote_ident(p.polname) || ' ON ' || {qc}"), "obj_description(p.oid, 'pg_policy')"),
        state = trigger_state("g.tgenabled"),
    )
}

const POST_LABELS: [&str; 11] = [
    "CONSTRAINT",
    "INDEX",
    "INDEX ATTACH",
    "CHECK CONSTRAINT",
    "RULE",
    "TRIGGER",
    "FK CONSTRAINT",
    "ROW SECURITY",
    "POLICY",
    "TRIGGER STATE",
    "REPLICA IDENTITY",
];

fn not_member(class: &str, oid: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM pg_depend dx WHERE dx.classid = '{class}'::regclass AND dx.objid = {oid} AND dx.deptype = 'e')")
}

fn collate(coll: &str, typ: &str) -> String {
    format!(
        "coalesce((SELECT ' COLLATE ' || quote_ident(cn.nspname) || '.' || quote_ident(co.collname)
                   FROM pg_collation co JOIN pg_namespace cn ON cn.oid = co.collnamespace
                   WHERE co.oid = {coll} AND {coll} <> (SELECT ct.typcollation FROM pg_type ct WHERE ct.oid = {typ})), '')"
    )
}

fn regproc(col: &str) -> String {
    format!("nullif({col}::oid, 0)::regproc::text")
}

fn modify(col: &str) -> String {
    format!("CASE {col} WHEN 'r' THEN 'READ_ONLY' WHEN 's' THEN 'SHAREABLE' ELSE 'READ_WRITE' END")
}

/// Every object the dump can create, one row each with the same columns: catalog, oid, kind, schema,
/// name, quoted name, why it can't be dumped, DDL, comment, COMMENT ON keyword, then relation flags, partition
/// key, INHERITS clause, partition parent and bound, and a table's storage parameters.
fn nodes_sql() -> String {
    let qt = "quote_ident(n.nspname) || '.' || quote_ident(t.typname)";
    let qc = "quote_ident(n.nspname) || '.' || quote_ident(c.relname)";
    let viewdef = "' AS' || chr(10) || rtrim(pg_get_viewdef(c.oid), ';')";
    let relopts = "coalesce(' WITH (' || array_to_string(c.reloptions, ', ') || ')', '')";
    format!(
        "SELECT 'pg_namespace'::regclass::oid, n.oid, 'schema', n.nspname::text, n.nspname::text, quote_ident(n.nspname),
                NULL::text, CASE WHEN n.nspname <> 'public' THEN 'CREATE SCHEMA ' || quote_ident(n.nspname) END,
                CASE WHEN n.nspname <> 'public' THEN obj_description(n.oid, 'pg_namespace') END, 'SCHEMA',
                false, false, false, false, NULL::oid, NULL::text, NULL::text, NULL::text, NULL::oid, NULL::text, NULL::text
         FROM pg_namespace n WHERE {USER_NS} AND {ns_member}
         UNION ALL
         SELECT 'pg_extension'::regclass::oid, x.oid, 'extension', n.nspname::text, x.extname::text, quote_ident(x.extname),
                NULL, 'CREATE EXTENSION IF NOT EXISTS ' || quote_ident(x.extname) || ' WITH SCHEMA ' || quote_ident(n.nspname),
                NULL, 'EXTENSION', false, false, false, false, NULL, NULL, NULL, NULL, NULL, NULL, NULL
         FROM pg_extension x JOIN pg_namespace n ON n.oid = x.extnamespace WHERE x.oid >= 16384
         UNION ALL
         SELECT 'pg_type'::regclass::oid, t.oid, 'type', n.nspname::text, t.typname::text, {qt},
                CASE WHEN EXISTS (SELECT 1 FROM pg_range r WHERE r.rngtypid = t.oid AND r.rngcanonical <> 0)
                     THEN 'range types with a canonical function are not supported'
                     WHEN t.typtype NOT IN ('e', 'd', 'c', 'r') THEN 'base types and pseudo-types are not supported' END,
                CASE t.typtype
                WHEN 'e' THEN 'CREATE TYPE ' || {qt} || ' AS ENUM (' || coalesce((
                    SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder)
                    FROM pg_enum e WHERE e.enumtypid = t.oid), '') || ')'
                WHEN 'c' THEN 'CREATE TYPE ' || {qt} || ' AS (' || coalesce((
                    SELECT string_agg(quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod) || {attr_coll},
                                      ', ' ORDER BY a.attnum)
                    FROM pg_attribute a WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped), '') || ')'
                WHEN 'd' THEN 'CREATE DOMAIN ' || {qt} || ' AS ' || format_type(t.typbasetype, t.typtypmod) || {dom_coll}
                    || coalesce(' DEFAULT ' || pg_get_expr(t.typdefaultbin, 'pg_type'::regclass), '')
                    || CASE WHEN t.typnotnull AND NOT EXISTS (
                           SELECT 1 FROM pg_constraint k WHERE k.contypid = t.oid AND k.contype = 'n') THEN ' NOT NULL' ELSE '' END
                    || coalesce((SELECT string_agg(' CONSTRAINT ' || quote_ident(k.conname) || ' ' || pg_get_constraintdef(k.oid),
                                                   '' ORDER BY k.conname)
                                 FROM pg_constraint k WHERE k.contypid = t.oid), '')
                WHEN 'r' THEN (SELECT 'CREATE TYPE ' || {qt} || ' AS RANGE (' || chr(10) || concat_ws(',' || chr(10),
                    '    subtype = ' || format_type(r.rngsubtype, NULL),
                    '    multirange_type_name = ' || (SELECT quote_ident(mn.nspname) || '.' || quote_ident(m.typname)
                        FROM pg_type m JOIN pg_namespace mn ON mn.oid = m.typnamespace WHERE m.oid = r.rngmultitypid),
                    '    subtype_opclass = ' || (SELECT quote_ident(on_.nspname) || '.' || quote_ident(oc.opcname)
                        FROM pg_opclass oc JOIN pg_namespace on_ ON on_.oid = oc.opcnamespace
                        WHERE oc.oid = r.rngsubopc AND NOT oc.opcdefault),
                    '    collation = ' || (SELECT quote_ident(cn.nspname) || '.' || quote_ident(co.collname)
                        FROM pg_collation co JOIN pg_namespace cn ON cn.oid = co.collnamespace
                        WHERE co.oid = r.rngcollation AND co.oid <> (SELECT ct.typcollation FROM pg_type ct WHERE ct.oid = r.rngsubtype)),
                    '    subtype_diff = ' || {subdiff}) || chr(10) || ')'
                    FROM pg_range r WHERE r.rngtypid = t.oid)
                END,
                obj_description(t.oid, 'pg_type'), CASE WHEN t.typtype = 'd' THEN 'DOMAIN' ELSE 'TYPE' END,
                false, false, false, false, NULL, NULL, NULL, NULL, NULL, NULL, NULL
         FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
         WHERE {USER_NS} AND {type_member} AND t.typtype <> 'm' AND NOT EXISTS (SELECT 1 FROM pg_type e WHERE e.typarray = t.oid)
           AND (t.typrelid = 0 OR (SELECT c.relkind FROM pg_class c WHERE c.oid = t.typrelid) = 'c')
         UNION ALL
         SELECT 'pg_proc'::regclass::oid, p.oid, 'function', n.nspname::text, p.proname::text,
                quote_ident(n.nspname) || '.' || quote_ident(p.proname) || '('
                    || CASE WHEN p.prokind = 'a' AND p.pronargs = 0 THEN '*' ELSE pg_get_function_identity_arguments(p.oid) END || ')',
                NULL,
                CASE WHEN p.prokind = 'a' THEN (SELECT 'CREATE AGGREGATE ' || quote_ident(n.nspname) || '.' || quote_ident(p.proname)
                    || '(' || CASE WHEN p.pronargs = 0 THEN '*' ELSE pg_get_function_arguments(p.oid) END || ') ('
                    || chr(10) || concat_ws(',' || chr(10),
                        '    SFUNC = ' || a.aggtransfn::regproc::text,
                        '    STYPE = ' || format_type(a.aggtranstype, NULL),
                        '    SSPACE = ' || nullif(a.aggtransspace, 0),
                        '    FINALFUNC = ' || {finalfn},
                        CASE WHEN a.aggfinalextra THEN '    FINALFUNC_EXTRA' END,
                        CASE WHEN a.aggfinalfn <> 0 THEN '    FINALFUNC_MODIFY = ' || {finalmodify} END,
                        '    COMBINEFUNC = ' || {combinefn},
                        '    SERIALFUNC = ' || {serialfn},
                        '    DESERIALFUNC = ' || {deserialfn},
                        '    INITCOND = ' || quote_literal(a.agginitval),
                        '    MSFUNC = ' || {mtransfn},
                        '    MINVFUNC = ' || {minvtransfn},
                        '    MSTYPE = ' || CASE WHEN a.aggmtranstype <> 0 THEN format_type(a.aggmtranstype, NULL) END,
                        '    MSSPACE = ' || nullif(a.aggmtransspace, 0),
                        '    MFINALFUNC = ' || {mfinalfn},
                        CASE WHEN a.aggmfinalextra THEN '    MFINALFUNC_EXTRA' END,
                        CASE WHEN a.aggmfinalfn <> 0 THEN '    MFINALFUNC_MODIFY = ' || {mfinalmodify} END,
                        '    MINITCOND = ' || quote_literal(a.aggminitval),
                        '    SORTOP = ' || (SELECT 'OPERATOR(' || quote_ident(o_n.nspname) || '.' || o.oprname || ')'
                            FROM pg_operator o JOIN pg_namespace o_n ON o_n.oid = o.oprnamespace WHERE o.oid = a.aggsortop),
                        CASE WHEN a.aggkind = 'h' THEN '    HYPOTHETICAL' END,
                        '    PARALLEL = ' || CASE p.proparallel WHEN 's' THEN 'SAFE' WHEN 'r' THEN 'RESTRICTED' END)
                    || chr(10) || ')' FROM pg_aggregate a WHERE a.aggfnoid = p.oid)
                ELSE pg_get_functiondef(p.oid) END,
                obj_description(p.oid, 'pg_proc'), CASE p.prokind WHEN 'p' THEN 'PROCEDURE' WHEN 'a' THEN 'AGGREGATE' ELSE 'FUNCTION' END,
                false, false, false, false, NULL, NULL, NULL, NULL, NULL, NULL, NULL
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE {USER_NS} AND {proc_member}
           AND NOT EXISTS (SELECT 1 FROM pg_depend di WHERE di.classid = 'pg_proc'::regclass AND di.objid = p.oid AND di.deptype = 'i')
         UNION ALL
         SELECT 'pg_class'::regclass::oid, c.oid,
                CASE c.relkind WHEN 'S' THEN 'sequence' WHEN 'v' THEN 'view' WHEN 'm' THEN 'matview' ELSE 'table' END,
                n.nspname::text, c.relname::text, {qc},
                CASE WHEN c.relkind = 'f' THEN 'foreign tables are not supported'
                     WHEN c.reloftype <> 0 THEN 'typed tables are not supported'
                END,
                CASE c.relkind
                WHEN 'S' THEN (SELECT 'CREATE SEQUENCE ' || {qc} || ' AS ' || format_type(s.seqtypid, NULL) || {SEQ_OPTIONS}
                               FROM pg_sequence s WHERE s.seqrelid = c.oid)
                WHEN 'v' THEN 'CREATE VIEW ' || {qc} || {relopts} || {viewdef}
                WHEN 'm' THEN 'CREATE MATERIALIZED VIEW ' || {qc} || {relopts} || {viewdef} || chr(10) || '  WITH NO DATA'
                END,
                obj_description(c.oid, 'pg_class'),
                CASE c.relkind WHEN 'S' THEN 'SEQUENCE' WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW' ELSE 'TABLE' END,
                c.relpersistence = 'u', c.relispopulated, c.relrowsecurity, c.relforcerowsecurity, o.refobjid, quote_ident(oa.attname),
                CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END,
                CASE WHEN NOT c.relispartition THEN (
                    SELECT 'INHERITS (' || string_agg(quote_ident(pn.nspname) || '.' || quote_ident(pc.relname), ', ' ORDER BY h.inhseqno) || ')'
                    FROM pg_inherits h JOIN pg_class pc ON pc.oid = h.inhparent JOIN pg_namespace pn ON pn.oid = pc.relnamespace
                    WHERE h.inhrelid = c.oid) END,
                CASE WHEN c.relispartition THEN (SELECT h.inhparent FROM pg_inherits h WHERE h.inhrelid = c.oid) END,
                pg_get_expr(c.relpartbound, c.oid),
                CASE WHEN c.relkind IN ('r', 'p') THEN nullif(array_to_string(coalesce(c.reloptions, '{{}}') || coalesce((
                    SELECT array_agg('toast.' || o) FROM pg_class tc, unnest(tc.reloptions) o WHERE tc.oid = c.reltoastrelid), '{{}}'),
                    ', '), '') END
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              LEFT JOIN pg_depend o ON c.relkind = 'S' AND o.classid = 'pg_class'::regclass AND o.objid = c.oid
                   AND o.refclassid = 'pg_class'::regclass AND o.refobjsubid > 0 AND o.deptype = 'a'
              LEFT JOIN pg_attribute oa ON oa.attrelid = o.refobjid AND oa.attnum = o.refobjsubid
         WHERE {USER_NS} AND {class_member} AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
           AND NOT (c.relkind = 'S' AND EXISTS (
               SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'i'))",
        ns_member = not_member("pg_namespace", "n.oid"),
        type_member = not_member("pg_type", "t.oid"),
        proc_member = not_member("pg_proc", "p.oid"),
        class_member = not_member("pg_class", "c.oid"),
        attr_coll = collate("a.attcollation", "a.atttypid"),
        subdiff = regproc("r.rngsubdiff"),
        finalfn = regproc("a.aggfinalfn"),
        combinefn = regproc("a.aggcombinefn"),
        serialfn = regproc("a.aggserialfn"),
        deserialfn = regproc("a.aggdeserialfn"),
        mtransfn = regproc("a.aggmtransfn"),
        minvtransfn = regproc("a.aggminvtransfn"),
        mfinalfn = regproc("a.aggmfinalfn"),
        finalmodify = modify("a.aggfinalmodify"),
        mfinalmodify = modify("a.aggmfinalmodify"),
        dom_coll = collate("t.typcollation", "t.typbasetype"),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Schema,
    Extension,
    Type,
    Function,
    Sequence,
    Table,
    View,
    MatView,
}

impl Kind {
    fn is_relation(self) -> bool {
        matches!(self, Kind::Table | Kind::View | Kind::MatView)
    }
}

type Key = (u32, u32);

struct Node {
    kind: Kind,
    key: Key,
    schema: String,
    name: String,
    qname: String,
    problem: Option<String>,
    ddl: Option<String>,
    comment: Option<String>,
    what: String,
    unlogged: bool,
    populated: bool,
    rls: bool,
    force_rls: bool,
    owned_by: Option<(u32, String)>,
    partition_key: Option<String>,
    inherits: Option<String>,
    /// The partitioned table this one is a partition of, and its bound.
    partition_of: Option<(u32, String)>,
    reloptions: Option<String>,
}

impl Node {
    fn label(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

struct Col {
    attnum: i32,
    name: String,
    typ: String,
    not_null: bool,
    identity: String,
    generated: String,
    default: Option<String>,
    comment: Option<String>,
    /// False for a column an inheritance child gets from its parents; a partition's columns are all its own.
    local: bool,
    default_oid: Option<u32>,
    /// `SET STATISTICS`, `SET STORAGE` and `SET COMPRESSION` clauses that differ from the defaults.
    settings: Vec<String>,
}

struct Constraint {
    rel: u32,
    kind: String,
    raw_name: String,
    name: String,
    def: String,
    validated: bool,
    references: u32,
    local: bool,
    cloned: bool,
    oid: u32,
    comment: Option<String>,
}

impl Constraint {
    /// A validated CHECK or NOT NULL goes in CREATE TABLE; a partition repeats its parent's because it is created on its own.
    fn inline(&self, n: &Node) -> bool {
        matches!(self.kind.as_str(), "c" | "n") && self.validated && (self.local || n.partition_of.is_some())
    }

    fn add(&self, n: &Node) -> String {
        // Children get a check or NOT NULL from their parent, and partitions an FK from their partitioned table.
        let recurse = matches!(self.kind.as_str(), "c" | "n") || (self.kind == "f" && n.partition_key.is_some());
        let only = if recurse { "" } else { "ONLY " };
        let comment = self.comment_on(n).map(|c| format!("\n{c}")).unwrap_or_default();
        format!("ALTER TABLE {only}{}\n    ADD CONSTRAINT {} {};{comment}", n.qname, self.name, self.def)
    }

    fn comment_on(&self, n: &Node) -> Option<String> {
        let c = self.comment.as_ref()?;
        Some(format!("COMMENT ON CONSTRAINT {} ON {} IS {};", self.name, n.qname, quote_literal(c, Backend::Postgres)))
    }
}

/// A column default or table CHECK that depends on something, by its oid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Part {
    Default(u32),
    Check(u32),
}

/// A default or CHECK written apart from its table, after what it depends on.
#[derive(Clone)]
struct Split {
    part: Part,
    table: usize,
    label: &'static str,
    sql: String,
}

struct Post {
    rank: usize,
    rel: usize,
    name: String,
    sql: String,
}

struct Catalog {
    nodes: Vec<Node>,
    /// pg_class oid → relation or sequence.
    relations: HashMap<u32, usize>,
    /// (dependent, prerequisite) pairs that order pre-data.
    order_edges: HashSet<(usize, usize)>,
    /// What post-data objects of a relation need besides it; followed only to pick what a table filter pulls in.
    extra_edges: HashSet<(usize, usize)>,
    /// Pre-data edges through a table's default or CHECK, which can be split from the table to break a cycle.
    soft_edges: Vec<(usize, usize, Part)>,
    /// Keys and unique constraints that a pre-data object relies on (a view grouping by a primary key), so they
    /// are written with their table.
    promoted: HashSet<u32>,
    /// (table oid, column) → (identity sequence, its options).
    identities: HashMap<(u32, i32), (String, String)>,
}

impl Catalog {
    async fn load(pg: &PgConn) -> DbResult<Catalog> {
        let mut nodes = Vec::new();
        for r in pg.rows(&nodes_sql(), &[]).await? {
            let kind = match r.get::<_, &str>(2) {
                "schema" => Kind::Schema,
                "extension" => Kind::Extension,
                "type" => Kind::Type,
                "function" => Kind::Function,
                "sequence" => Kind::Sequence,
                "view" => Kind::View,
                "matview" => Kind::MatView,
                _ => Kind::Table,
            };
            let owner: Option<u32> = r.get(14);
            nodes.push(Node {
                kind,
                key: (r.get(0), r.get(1)),
                schema: r.get(3),
                name: r.get(4),
                qname: r.get(5),
                problem: r.get(6),
                ddl: r.get(7),
                comment: r.get(8),
                what: r.get(9),
                unlogged: r.get(10),
                populated: r.get(11),
                rls: r.get(12),
                force_rls: r.get(13),
                owned_by: owner.zip(r.get(15)),
                partition_key: r.get(16),
                inherits: r.get(17),
                partition_of: r.get::<_, Option<u32>>(18).zip(r.get(19)),
                reloptions: r.get(20),
            });
        }
        let index: HashMap<Key, usize> = nodes.iter().enumerate().map(|(i, n)| (n.key, i)).collect();
        let owners: HashMap<Key, (Key, bool)> =
            pg.rows(OWNERS, &[]).await?.iter().map(|r| ((r.get(0), r.get(1)), ((r.get(2), r.get(3)), r.get(4)))).collect();
        let resolve = |mut key: Key| {
            let mut post = false;
            for _ in 0..8 {
                if let Some(&i) = index.get(&key) {
                    return Some((i, post));
                }
                let &(next, p) = owners.get(&key)?;
                post |= p;
                key = next;
            }
            None
        };
        let (mut order_edges, mut extra_edges, mut soft_edges, mut promoted) =
            (HashSet::new(), HashSet::new(), Vec::new(), HashSet::new());
        for r in pg.rows(DEPENDS, &[]).await? {
            let (Some((a, pa)), Some((b, pb))) = (resolve((r.get(0), r.get(1))), resolve((r.get(2), r.get(3)))) else {
                continue;
            };
            if a == b {
                continue;
            }
            let part = match r.get::<_, Option<&str>>(4) {
                Some("d") => Some(Part::Default(r.get(1))),
                Some("k") => Some(Part::Check(r.get(1))),
                _ => None,
            };
            if !pa && !pb {
                match part {
                    Some(part) => soft_edges.push((a, b, part)),
                    None => _ = order_edges.insert((a, b)),
                }
            } else if !pa && r.get::<_, bool>(5) && nodes[b].kind.is_relation() {
                promoted.insert(r.get(3));
                order_edges.insert((a, b));
            } else if !nodes[b].kind.is_relation() {
                extra_edges.insert((a, b));
            }
        }
        let identities = pg
            .rows(&identities_sql(), &[])
            .await?
            .iter()
            .map(|r| ((r.get(0), r.get(1)), (r.get(2), r.get(3))))
            .collect();
        let relations = nodes.iter().enumerate().filter(|(_, n)| n.kind >= Kind::Sequence).map(|(i, n)| (n.key.1, i)).collect();
        Ok(Catalog { nodes, relations, order_edges, extra_edges, soft_edges, promoted, identities })
    }

    fn sort_key(&self, i: usize) -> (Kind, &str, &str, &str) {
        let n = &self.nodes[i];
        (n.kind, &n.schema, &n.name, &n.qname)
    }

    fn find(&self, wanted: &str, search_path: &[String], db: &str) -> DbResult<usize> {
        let rels: Vec<usize> = (0..self.nodes.len()).filter(|&i| self.nodes[i].kind.is_relation()).collect();
        if let Some((schema, name)) = wanted.split_once('.')
            && let Some(&i) = rels.iter().find(|&&i| self.nodes[i].schema == schema && self.nodes[i].name == name)
        {
            return Ok(i);
        }
        let named: Vec<usize> = rels.into_iter().filter(|&i| self.nodes[i].name == wanted).collect();
        if let Some(i) = search_path.iter().find_map(|s| named.iter().copied().find(|&i| &self.nodes[i].schema == s)) {
            return Ok(i);
        }
        match named.as_slice() {
            [i] => Ok(*i),
            [] => Err(DbError::other(format!("no table or view named {wanted} in {db}"))),
            _ => Err(DbError::other(format!("{wanted} is ambiguous in {db}: name it as schema.{wanted}"))),
        }
    }

    /// The objects to dump in priority order: everything, or the named relations plus what they need.
    fn choose(&self, wanted: &[String], search_path: &[String], db: &str) -> DbResult<Vec<usize>> {
        let mut chosen = vec![wanted.is_empty(); self.nodes.len()];
        let mut needs: HashMap<usize, Vec<usize>> = HashMap::new();
        let soft = self.soft_edges.iter().map(|&(a, b, _)| (a, b));
        for (a, b) in self.order_edges.iter().chain(&self.extra_edges).copied().chain(soft) {
            needs.entry(a).or_default().push(b);
        }
        let mut partitions: HashMap<u32, Vec<usize>> = HashMap::new();
        for (i, n) in self.nodes.iter().enumerate() {
            if let Some((parent, _)) = &n.partition_of {
                partitions.entry(*parent).or_default().push(i);
            }
        }
        let mut stack = Vec::new();
        for w in wanted {
            stack.push((self.find(w, search_path, db)?, true));
        }
        let mut expanded = vec![false; self.nodes.len()];
        while let Some((i, expand)) = stack.pop() {
            if !chosen[i] {
                chosen[i] = true;
                stack.extend(needs.get(&i).into_iter().flatten().map(|&j| (j, true)));
                // A partition needs its parent to attach to, not the parent's other partitions.
                if let Some(&p) = self.nodes[i].partition_of.as_ref().and_then(|(p, _)| self.relations.get(p)) {
                    stack.push((p, false));
                }
            }
            if expand && !expanded[i] {
                expanded[i] = true;
                stack.extend(partitions.get(&self.nodes[i].key.1).into_iter().flatten().map(|&c| (c, true)));
            }
        }
        let mut list: Vec<usize> = (0..self.nodes.len()).filter(|&i| chosen[i]).collect();
        if let Some(n) = list.iter().map(|&i| &self.nodes[i]).find(|n| n.problem.is_some()) {
            let why = n.problem.as_deref().unwrap_or_default();
            return Err(DbError::other(format!("can't dump {} {}: {why}", n.what.to_lowercase(), n.qname)));
        }
        list.sort_by(|&a, &b| self.sort_key(a).cmp(&self.sort_key(b)));
        Ok(list)
    }
}

/// Kahn's algorithm taking ready items in `sorted` order; returns the order and what is left in cycles.
fn topo(sorted: &[usize], edges: &HashSet<(usize, usize)>) -> (Vec<usize>, Vec<usize>) {
    let rank: HashMap<usize, usize> = sorted.iter().enumerate().map(|(r, &i)| (i, r)).collect();
    let mut waiting = vec![0usize; sorted.len()];
    let mut next = vec![Vec::new(); sorted.len()];
    for (d, p) in edges {
        if let (Some(&rd), Some(&rp)) = (rank.get(d), rank.get(p)) {
            waiting[rd] += 1;
            next[rp].push(rd);
        }
    }
    let mut ready: BinaryHeap<Reverse<usize>> = (0..sorted.len()).filter(|&r| waiting[r] == 0).map(Reverse).collect();
    let mut order = Vec::with_capacity(sorted.len());
    while let Some(Reverse(r)) = ready.pop() {
        order.push(sorted[r]);
        for &n in &next[r] {
            waiting[n] -= 1;
            if waiting[n] == 0 {
                ready.push(Reverse(n));
            }
        }
    }
    let stuck = (0..sorted.len()).filter(|&r| waiting[r] > 0).map(|r| sorted[r]).collect();
    (order, stuck)
}

/// pg_dump's `--lock-wait-timeout`, fixed: a queued exclusive lock must not stall the dump and everyone behind it.
const LOCK_WAIT: &str = "10s";

const NO_USAGE: &str = "SELECT quote_ident(n.nspname) FROM pg_namespace n
    WHERE n.nspname <> 'information_schema' AND n.nspname !~ '^pg_' AND NOT has_schema_privilege(n.oid, 'USAGE') ORDER BY 1";

/// Locks the tables before reading them, then fails if one was truncated or rewritten after the snapshot was
/// taken: COPY would read the new contents, which the snapshot doesn't protect.
async fn lock(pg: &PgConn, cat: &Catalog, tables: &[usize]) -> DbResult<()> {
    if tables.is_empty() {
        return Ok(());
    }
    let list: Vec<&str> = tables.iter().map(|&i| cat.nodes[i].qname.as_str()).collect();
    pg.rows(&format!("SET lock_timeout = '{LOCK_WAIT}'"), &[]).await?;
    if let Err(e) = pg.rows(&format!("LOCK TABLE {} IN ACCESS SHARE MODE", list.join(", ")), &[]).await {
        return Err(match e.code.as_deref() {
            Some("55P03") => DbError::other(format!(
                "can't lock the tables to dump: another session has held a conflicting lock on one of them for over {LOCK_WAIT}"
            )),
            _ => e,
        });
    }
    pg.rows("SET lock_timeout = 0", &[]).await?;
    let oids: Vec<u32> = tables.iter().map(|&i| cat.nodes[i].key.1).collect();
    let p: [(&(dyn ToSql + Sync), Type); 1] = [(&oids, Type::OID_ARRAY)];
    let changed = pg
        .rows(
            "SELECT c.oid::regclass::text FROM pg_class c WHERE c.oid = ANY($1) AND c.relfilenode <> 0
               AND pg_relation_filenode(c.oid) IS DISTINCT FROM c.relfilenode ORDER BY 1",
            &p,
        )
        .await?;
    match changed.first() {
        Some(r) => Err(DbError::other(format!(
            "{} was truncated or rewritten while the dump was starting; run the dump again",
            r.get::<_, String>(0)
        ))),
        None => Ok(()),
    }
}

/// Pre-data in dependency order. A cycle through a table's default or CHECK (a function the default calls reads
/// the table) is broken as pg_dump does: that default or CHECK is split out and written after what it needs.
/// Indexes past the node list stand for the returned splits.
fn order_pre_data(
    cat: &Catalog,
    chosen: &[usize],
    columns: &HashMap<u32, Vec<Col>>,
    constraints: &[Constraint],
) -> DbResult<(Vec<usize>, Vec<Split>)> {
    let mut splittable: HashMap<Part, Split> = HashMap::new();
    let mut elsewhere: HashSet<Part> = HashSet::new();
    for &table in chosen.iter().filter(|&&i| cat.nodes[i].kind == Kind::Table) {
        let n = &cat.nodes[table];
        for c in columns.get(&n.key.1).into_iter().flatten() {
            if let (Some(oid), "", "", Some(d)) = (c.default_oid, c.identity.as_str(), c.generated.as_str(), &c.default) {
                let sql = format!("ALTER TABLE ONLY {} ALTER COLUMN {} SET DEFAULT {d};", n.qname, c.name);
                let part = Part::Default(oid);
                splittable.insert(part, Split { part, table, label: "DEFAULT", sql });
            }
        }
    }
    for k in constraints.iter().filter(|k| k.kind == "c") {
        let part = Part::Check(k.oid);
        match cat.relations.get(&k.rel) {
            Some(&table) if k.inline(&cat.nodes[table]) => {
                let sql = k.add(&cat.nodes[table]);
                splittable.insert(part, Split { part, table, label: "CHECK CONSTRAINT", sql });
            }
            _ => _ = elsewhere.insert(part),
        }
    }
    let mut hard = cat.order_edges.clone();
    let mut soft = Vec::new();
    for &(a, b, part) in &cat.soft_edges {
        if splittable.contains_key(&part) {
            soft.push((a, b, part));
        } else if !elsewhere.contains(&part) {
            hard.insert((a, b));
        }
    }
    let base = cat.nodes.len();
    let mut split: Vec<Part> = Vec::new();
    loop {
        let mut sorted = chosen.to_vec();
        let mut edges = hard.clone();
        for (j, p) in split.iter().enumerate() {
            sorted.push(base + j);
            edges.insert((base + j, splittable[p].table));
        }
        for &(a, b, p) in &soft {
            edges.insert((split.iter().position(|&q| q == p).map_or(a, |j| base + j), b));
        }
        let (order, stuck) = topo(&sorted, &edges);
        if stuck.is_empty() {
            return Ok((order, split.iter().map(|p| splittable[p].clone()).collect()));
        }
        let stuck: HashSet<usize> = stuck.into_iter().collect();
        let before = split.len();
        for &(a, b, p) in &soft {
            if stuck.contains(&a) && stuck.contains(&b) && !split.contains(&p) {
                split.push(p);
            }
        }
        if split.len() == before {
            let mut names: Vec<&str> = stuck.iter().filter(|&&i| i < base).map(|&i| cat.nodes[i].qname.as_str()).collect();
            names.sort_unstable();
            return Err(DbError::other(format!(
                "can't order the dump: these objects depend on each other in a cycle: {}",
                names.join(", ")
            )));
        }
        split.sort_by(|p, q| {
            let (x, y) = (&splittable[p], &splittable[q]);
            (cat.sort_key(x.table), &x.sql).cmp(&(cat.sort_key(y.table), &y.sql))
        });
    }
}

pub async fn dump(
    spec: &ConnSpec,
    out: &mut (dyn Write + Send),
    opts: &DumpOptions,
    progress: OnProgress<'_>,
) -> DbResult<DumpSummary> {
    let pg = PgConn::connect(spec).await?;
    let search_path: Vec<String> =
        pg.rows("SELECT current_schemas(false)::text[]", &[]).await?.first().map(|r| r.get(0)).unwrap_or_default();
    let version_num: i32 = pg.rows("SELECT current_setting('server_version_num')::int4", &[]).await?[0].get(0);
    for sql in SESSION {
        pg.rows(sql, &[]).await?;
    }
    let db = pg.info().database.clone().unwrap_or_default();
    let version = pg.info().version.clone();

    let cat = Catalog::load(&pg).await?;
    let chosen = cat.choose(&opts.tables, &search_path, &db)?;
    let tables: Vec<usize> = chosen.iter().copied().filter(|&i| cat.nodes[i].kind == Kind::Table).collect();
    lock(&pg, &cat, &tables).await?;
    let unreadable: Vec<String> = match opts.tables.is_empty() {
        true => pg.rows(NO_USAGE, &[]).await?.iter().map(|r| r.get(0)).collect(),
        false => Vec::new(),
    };
    let rels: Vec<u32> = chosen.iter().filter(|&&i| cat.nodes[i].kind.is_relation()).map(|&i| cat.nodes[i].key.1).collect();
    let p: [(&(dyn ToSql + Sync), Type); 1] = [(&rels, Type::OID_ARRAY)];
    let mut columns: HashMap<u32, Vec<Col>> = HashMap::new();
    for r in pg.rows(&columns_sql(version_num), &p).await? {
        columns.entry(r.get(0)).or_default().push(Col {
            attnum: r.get(1),
            name: r.get(2),
            typ: r.get(3),
            not_null: r.get(4),
            identity: r.get(5),
            generated: r.get(6),
            default: r.get(7),
            comment: r.get(8),
            local: r.get(9),
            default_oid: r.get(10),
            settings: r.get(11),
        });
    }
    let constraints: Vec<Constraint> = pg
        .rows(CONSTRAINTS, &p)
        .await?
        .iter()
        .map(|r| Constraint {
            rel: r.get(0),
            kind: r.get(1),
            raw_name: r.get(2),
            name: r.get(3),
            def: r.get(4),
            validated: r.get(5),
            references: r.get(6),
            local: r.get(7),
            cloned: r.get(8),
            oid: r.get(9),
            comment: r.get(10),
        })
        .collect();
    let (steps, splits) = order_pre_data(&cat, &chosen, &columns, &constraints)?;
    let order: Vec<usize> = steps.iter().copied().filter(|&i| i < cat.nodes.len()).collect();
    let post = post_data(&cat, &tables, &constraints, pg.rows(&post_sql(), &p).await?);

    let mut d = Dumper { pg, out, progress, summary: DumpSummary::default() };
    d.w(format!("-- quarry dump of {} ({version})\n", one_line(&db)))?;
    if !unreadable.is_empty() {
        d.w(format!("-- Skipped: schemas {} (no USAGE privilege)\n", one_line(&unreadable.join(", "))))?;
    }
    d.w("\n")?;
    d.w(PREAMBLE)?;
    d.summary.tables = tables.len();
    if !opts.data_only {
        let detached: HashSet<Part> = splits.iter().map(|s| s.part).collect();
        for &i in &steps {
            match i.checked_sub(cat.nodes.len()) {
                Some(j) => {
                    let s = &splits[j];
                    d.banner(&cat.nodes[s.table], s.label)?;
                    d.w(format!("{}\n\n", s.sql))?;
                }
                None => d.pre_data(&cat, &cat.nodes[i], &columns, &constraints, &detached)?,
            }
        }
        for &i in &order {
            let n = &cat.nodes[i];
            if let Some((table, col)) = &n.owned_by
                && let Some(&t) = cat.relations.get(table)
                && order.contains(&t)
            {
                d.w(format!("ALTER SEQUENCE {} OWNED BY {}.{col};\n\n", n.qname, cat.nodes[t].qname))?;
            }
        }
        for &i in &order {
            let n = &cat.nodes[i];
            if let Some((parent, bound)) = &n.partition_of
                && let Some(&p) = cat.relations.get(parent)
            {
                d.banner(n, "TABLE ATTACH")?;
                d.w(format!("ALTER TABLE ONLY {} ATTACH PARTITION {} {bound};\n\n", cat.nodes[p].qname, n.qname))?;
            }
        }
    }
    if !opts.schema_only {
        d.data(&cat, &tables, &columns, &constraints, opts.data_only).await?;
        d.sequence_values(&cat, &order, &tables).await?;
    }
    if !opts.data_only {
        for item in &post {
            let n = &cat.nodes[item.rel];
            let name = format!("{} {}", n.label(), item.name);
            (d.progress)(name.trim_end(), d.summary.rows);
            let label = POST_LABELS[item.rank];
            d.w(format!("--\n-- Name: {}; Type: {label}\n--\n\n{}\n\n", one_line(name.trim_end()), item.sql))?;
            if !matches!(label, "ROW SECURITY" | "INDEX ATTACH" | "TRIGGER STATE" | "REPLICA IDENTITY") {
                d.summary.other_objects += 1;
            }
        }
    }
    if !opts.schema_only {
        for &i in order.iter().filter(|&&i| cat.nodes[i].kind == Kind::MatView && cat.nodes[i].populated) {
            d.w(format!("REFRESH MATERIALIZED VIEW {};\n\n", cat.nodes[i].qname))?;
        }
    }
    d.w("-- Dump completed\n")?;
    d.out.flush().map_err(io_err)?;
    let _ = d.pg.rows("ROLLBACK", &[]).await;
    Ok(d.summary)
}

fn post_data(cat: &Catalog, tables: &[usize], constraints: &[Constraint], rows: Vec<tokio_postgres::Row>) -> Vec<Post> {
    let rel = |oid: u32| cat.relations.get(&oid).copied();
    let mut post = Vec::new();
    for k in constraints {
        let rank = match k.kind.as_str() {
            "p" | "u" | "x" if !cat.promoted.contains(&k.oid) => 0,
            "c" | "n" if !k.validated && k.local => 3,
            "f" if !k.cloned => 6,
            _ => continue,
        };
        if let Some(i) = rel(k.rel) {
            post.push(Post { rank, rel: i, name: k.raw_name.clone(), sql: k.add(&cat.nodes[i]) });
        }
    }
    for r in rows {
        if let Some(i) = rel(r.get(0)) {
            post.push(Post { rank: r.get::<_, i32>(1) as usize, rel: i, name: r.get(2), sql: r.get(3) });
        }
    }
    for &i in tables.iter().filter(|&&i| cat.nodes[i].rls) {
        let q = &cat.nodes[i].qname;
        let mut sql = format!("ALTER TABLE {q} ENABLE ROW LEVEL SECURITY;");
        if cat.nodes[i].force_rls {
            sql += &format!("\nALTER TABLE {q} FORCE ROW LEVEL SECURITY;");
        }
        post.push(Post { rank: 7, rel: i, name: String::new(), sql });
    }
    post.sort_by(|a, b| {
        let (na, nb) = (&cat.nodes[a.rel], &cat.nodes[b.rel]);
        (a.rank, &na.schema, &na.name, &a.name).cmp(&(b.rank, &nb.schema, &nb.name, &b.name))
    });
    post
}

struct Dumper<'a> {
    pg: PgConn,
    out: &'a mut (dyn Write + Send),
    progress: OnProgress<'a>,
    summary: DumpSummary,
}

impl Dumper<'_> {
    fn w(&mut self, s: impl AsRef<[u8]>) -> DbResult<()> {
        self.out.write_all(s.as_ref()).map_err(io_err)
    }

    fn banner(&mut self, n: &Node, what: &str) -> DbResult<()> {
        self.w(format!("--\n-- Name: {}; Type: {what}\n--\n\n", one_line(&n.qname)))
    }

    fn pre_data(
        &mut self,
        cat: &Catalog,
        n: &Node,
        columns: &HashMap<u32, Vec<Col>>,
        constraints: &[Constraint],
        detached: &HashSet<Part>,
    ) -> DbResult<()> {
        let cols = columns.get(&n.key.1).map(Vec::as_slice).unwrap_or_default();
        let own: Vec<&Constraint> = constraints.iter().filter(|k| k.rel == n.key.1).collect();
        let inline: Vec<&Constraint> =
            own.iter().copied().filter(|k| k.inline(n) && !detached.contains(&Part::Check(k.oid))).collect();
        let ddl = match n.kind {
            Kind::Table => self.create_table(cat, n, cols, &inline, detached),
            _ => match &n.ddl {
                Some(ddl) => ddl.trim_end().to_string(),
                None => return Ok(()),
            },
        };
        (self.progress)(&n.label(), self.summary.rows);
        self.banner(n, &n.what)?;
        let mut s = format!("{ddl};\n");
        if let Some(c) = &n.comment {
            s += &format!("\nCOMMENT ON {} {} IS {};\n", n.what, n.qname, quote_literal(c, Backend::Postgres));
        }
        for col in cols {
            if let Some(c) = &col.comment {
                s += &format!("COMMENT ON COLUMN {}.{} IS {};\n", n.qname, col.name, quote_literal(c, Backend::Postgres));
            }
        }
        if n.kind == Kind::Table {
            for c in inline.iter().filter_map(|k| k.comment_on(n)) {
                s += &format!("{c}\n");
            }
            for k in own.iter().filter(|k| cat.promoted.contains(&k.oid)) {
                s += &format!("\n{}\n", k.add(n));
                self.summary.other_objects += 1;
            }
        }
        self.w(s + "\n")?;
        match n.kind {
            Kind::Table => {}
            Kind::View | Kind::MatView => self.summary.views += 1,
            _ => self.summary.other_objects += 1,
        }
        Ok(())
    }

    fn create_table(&self, cat: &Catalog, n: &Node, cols: &[Col], inline: &[&Constraint], detached: &HashSet<Part>) -> String {
        let partition = n.partition_of.is_some();
        let split = |c: &Col| c.default_oid.is_some_and(|o| detached.contains(&Part::Default(o)));
        let mut lines = Vec::new();
        let mut alters = String::new();
        for c in cols.iter().filter(|c| !c.local) {
            if c.not_null {
                alters += &format!(";\nALTER TABLE ONLY {} ALTER COLUMN {} SET NOT NULL", n.qname, c.name);
            }
            if let ("", "", Some(d)) = (c.identity.as_str(), c.generated.as_str(), &c.default)
                && !split(c)
            {
                alters += &format!(";\nALTER TABLE ONLY {} ALTER COLUMN {} SET DEFAULT {d}", n.qname, c.name);
            }
        }
        for c in cols {
            for setting in &c.settings {
                alters += &format!(";\nALTER TABLE ONLY {} ALTER COLUMN {} {setting}", n.qname, c.name);
            }
        }
        for c in cols.iter().filter(|c| c.local) {
            let mut line = format!("    {} {}", c.name, c.typ);
            match (c.identity.as_str(), c.generated.as_str(), &c.default) {
                // A partition uses the identity sequence of its partitioned table.
                (id @ ("a" | "d"), _, _) if !partition => {
                    let how = if id == "a" { "ALWAYS" } else { "BY DEFAULT" };
                    line += &format!(" GENERATED {how} AS IDENTITY");
                    if let Some((_, opts)) = cat.identities.get(&(n.key.1, c.attnum)) {
                        line += &format!(" ({opts})");
                    }
                }
                ("", "s", Some(e)) => line += &format!(" GENERATED ALWAYS AS ({e}) STORED"),
                ("", "v", Some(e)) => line += &format!(" GENERATED ALWAYS AS ({e}) VIRTUAL"),
                (_, _, Some(d)) if !split(c) => line += &format!(" DEFAULT {d}"),
                _ => {}
            }
            if c.not_null {
                line += " NOT NULL";
            }
            lines.push(line);
        }
        for k in inline {
            lines.push(format!("    CONSTRAINT {} {}", k.name, k.def));
        }
        let unlogged = if n.unlogged { "UNLOGGED " } else { "" };
        let inherits = n.inherits.as_ref().map(|s| format!("\n{s}")).unwrap_or_default();
        let key = n.partition_key.as_ref().map(|s| format!("\nPARTITION BY {s}")).unwrap_or_default();
        let with = n.reloptions.as_ref().map(|s| format!("\nWITH ({s})")).unwrap_or_default();
        format!("CREATE {unlogged}TABLE {} (\n{}\n){inherits}{key}{with}{alters}", n.qname, lines.join(",\n"))
    }

    async fn data(
        &mut self,
        cat: &Catalog,
        tables: &[usize],
        columns: &HashMap<u32, Vec<Col>>,
        constraints: &[Constraint],
        data_only: bool,
    ) -> DbResult<()> {
        let fks: HashSet<(usize, usize)> = constraints
            .iter()
            .filter(|k| k.kind == "f" && k.rel != k.references)
            .filter_map(|k| Some((*cat.relations.get(&k.rel)?, *cat.relations.get(&k.references)?)))
            .collect();
        let mut sorted: Vec<usize> = tables.iter().copied().filter(|&i| cat.nodes[i].partition_key.is_none()).collect();
        sorted.sort_by(|&a, &b| cat.sort_key(a).cmp(&cat.sort_key(b)));
        let (mut order, stuck) = topo(&sorted, &fks);
        if data_only && !stuck.is_empty() {
            let names: Vec<String> = stuck.iter().map(|&i| one_line(&cat.nodes[i].qname)).collect();
            self.w(format!(
                "-- Foreign keys between {} form a cycle: load this data with those constraints dropped or deferred.\n\n",
                names.join(", ")
            ))?;
        }
        order.extend(stuck);
        for i in order {
            let n = &cat.nodes[i];
            let cols = columns.get(&n.key.1).map(Vec::as_slice).unwrap_or_default();
            self.copy(n, cols).await?;
        }
        Ok(())
    }

    async fn copy(&mut self, n: &Node, cols: &[Col]) -> DbResult<()> {
        let names: Vec<&str> = cols.iter().filter(|c| c.generated.is_empty()).map(|c| c.name.as_str()).collect();
        let list = if names.is_empty() { String::new() } else { format!(" ({})", names.join(", ")) };
        let label = n.label();
        (self.progress)(&label, self.summary.rows);
        self.banner(n, "TABLE DATA")?;
        self.w(format!("COPY {}{list} FROM stdin;\n", n.qname))?;
        let cancel = self.pg.cancel_handle();
        let mut copy = self.pg.copy_out(&format!("COPY {}{list} TO STDOUT", n.qname)).await?;
        while let Some(row) = copy.next().await {
            let row = row?;
            if let Err(e) = self.out.write_all(&row) {
                // Dropping the copy would leave the server streaming the rest of the table to nobody.
                let _ = cancel.cancel().await;
                while let Some(Ok(_)) = copy.next().await {}
                return Err(io_err(e));
            }
            self.summary.rows += 1;
            if self.summary.rows.is_multiple_of(PROGRESS_ROWS) {
                (self.progress)(&label, self.summary.rows);
            }
        }
        drop(copy);
        self.w("\\.\n\n")
    }

    async fn sequence_values(&mut self, cat: &Catalog, order: &[usize], tables: &[usize]) -> DbResult<()> {
        let mut seqs: Vec<&str> =
            order.iter().filter(|&&i| cat.nodes[i].kind == Kind::Sequence).map(|&i| cat.nodes[i].qname.as_str()).collect();
        let table_oids: HashSet<u32> = tables.iter().map(|&i| cat.nodes[i].key.1).collect();
        seqs.extend(cat.identities.iter().filter(|((t, _), _)| table_oids.contains(t)).map(|(_, (s, _))| s.as_str()));
        seqs.sort_unstable();
        for seq in seqs {
            let rows = self.pg.rows(&format!("SELECT last_value, is_called FROM {seq}"), &[]).await?;
            let Some(r) = rows.first() else { continue };
            let (last, called): (i64, bool) = (r.get(0), r.get(1));
            self.w(format!(
                "SELECT pg_catalog.setval({}, {last}, {called});\n\n",
                quote_literal(seq, Backend::Postgres)
            ))?;
        }
        Ok(())
    }
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

fn io_err(e: std::io::Error) -> DbError {
    DbError::other(format!("writing the dump failed: {e}"))
}
