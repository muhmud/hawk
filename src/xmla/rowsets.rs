//! The rowsets of `Discover`: what a client reads of the server and its cubes, each a
//! table of named, typed columns. The columns are those Analysis Services gives, which
//! clients such as Excel expect, and a row leaves out what hawk has no value for.
//!
//! Glossary:
//!   restriction  a column and the values a row's value of it has to be one of, from the
//!                request's `RestrictionList`. Names compare without case, as in MDX
//!   tree op      the restriction `TREE_OP` of `MDSCHEMA_MEMBERS`, the bits of which
//!                relatives of `MEMBER_UNIQUE_NAME` to give; see `tree`

use anyhow::{bail, Result};

use super::model::{Cube, Facts, Hierarchy};

/// A rowset: the name and XSD type of each column, and rows of a text or none for each.
pub struct Rowset {
    pub columns: &'static [(&'static str, &'static str)],
    pub rows: Vec<Vec<Option<String>>>,
}

/// The bits of `TREE_OP`.
mod tree {
    pub const CHILDREN: u32 = 1;
    pub const SIBLINGS: u32 = 2;
    pub const PARENT: u32 = 4;
    pub const SELF: u32 = 8;
    pub const DESCENDANTS: u32 = 16;
    pub const ANCESTORS: u32 = 32;
}

const STRING: &str = "xsd:string";
const INT: &str = "xsd:int";
const UNSIGNED: &str = "xsd:unsignedInt";
const SHORT: &str = "xsd:unsignedShort";
const BOOLEAN: &str = "xsd:boolean";
const TIME: &str = "xsd:dateTime";
const UUID: &str = "uuid";
/// The type of `DISCOVER_SCHEMA_ROWSETS`' `Restrictions`, a list of elements whose text
/// is written as it is, not escaped; see `restrictions()`.
pub const RESTRICTIONS: &str = "restrictions";

/// A rowset `discover()` gives: its name, the GUID by which OLE DB clients such as
/// Excel know it, what it describes, or "None" for one that is always empty, and the
/// columns a request may restrict, with their types.
///
/// NOTE: Excel lists cubes only if `DISCOVER_SCHEMA_ROWSETS` gives `MDSCHEMA_CUBES` with
/// its GUID. Without it, Excel offers a dialog of databases and tables instead.
pub struct Schema {
    pub name: &'static str,
    pub guid: &'static str,
    pub about: &'static str,
    pub restrictions: &'static [(&'static str, &'static str)],
}

pub const SCHEMAS: &[Schema] = &[
    Schema {
        name: "DISCOVER_DATASOURCES",
        guid: "06C03D41-F66D-49F3-B1B8-987F7AF4CF18",
        about: "The server",
        restrictions: &[
            ("DataSourceName", "xsd:string"),
            ("URL", "xsd:string"),
            ("ProviderName", "xsd:string"),
            ("ProviderType", "xsd:string"),
            ("AuthenticationMode", "xsd:string"),
        ],
    },
    Schema {
        name: "DISCOVER_PROPERTIES",
        guid: "4B40ADFB-8B09-4758-97BB-636E8AE97BCF",
        about: "The properties of the server and of a request",
        restrictions: &[("PropertyName", "xsd:string")],
    },
    Schema {
        name: "DISCOVER_SCHEMA_ROWSETS",
        guid: "EEA0302B-7922-4992-8991-0E605D0E5593",
        about: "These rowsets",
        restrictions: &[("SchemaName", "xsd:string")],
    },
    Schema {
        name: "DISCOVER_ENUMERATORS",
        guid: "55A9E78B-ACCB-45B4-95A6-94C5065617A7",
        about: "None",
        restrictions: &[("EnumName", "xsd:string")],
    },
    Schema {
        name: "DISCOVER_KEYWORDS",
        guid: "1426C443-4CDD-4A40-8F45-572FAB9BBAA1",
        about: "None",
        restrictions: &[("Keyword", "xsd:string")],
    },
    Schema {
        name: "DISCOVER_LITERALS",
        guid: "C3EF5ECB-0A07-4665-A140-B075722DBDC2",
        about: "How names are written",
        restrictions: &[("LiteralName", "xsd:string")],
    },
    Schema {
        name: "DISCOVER_INSTANCES",
        guid: "20518699-2474-4C15-9885-0E947EC7A7E3",
        about: "None",
        restrictions: &[("INSTANCE_NAME", "xsd:string")],
    },
    Schema {
        name: "DISCOVER_XML_METADATA",
        guid: "3444B255-171E-4CB9-AD98-19E57888A75F",
        about: "None",
        restrictions: &[("ObjectExpansion", "xsd:string")],
    },
    Schema {
        name: "DBSCHEMA_CATALOGS",
        guid: "C8B52211-5CF3-11CE-ADE5-00AA0044773D",
        about: "The catalog of the cubes",
        restrictions: &[("CATALOG_NAME", "xsd:string")],
    },
    Schema {
        name: "DBSCHEMA_TABLES",
        guid: "C8B52229-5CF3-11CE-ADE5-00AA0044773D",
        about: "None",
        restrictions: &[
            ("TABLE_CATALOG", "xsd:string"),
            ("TABLE_SCHEMA", "xsd:string"),
            ("TABLE_NAME", "xsd:string"),
            ("TABLE_TYPE", "xsd:string"),
        ],
    },
    Schema {
        name: "DBSCHEMA_COLUMNS",
        guid: "C8B52214-5CF3-11CE-ADE5-00AA0044773D",
        about: "None",
        restrictions: &[
            ("TABLE_CATALOG", "xsd:string"),
            ("TABLE_SCHEMA", "xsd:string"),
            ("TABLE_NAME", "xsd:string"),
            ("COLUMN_NAME", "xsd:string"),
        ],
    },
    Schema {
        name: "MDSCHEMA_CUBES",
        guid: "C8B522D8-5CF3-11CE-ADE5-00AA0044773D",
        about: "The cubes",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("CUBE_TYPE", "xsd:string"),
            ("BASE_CUBE_NAME", "xsd:string"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_DIMENSIONS",
        guid: "C8B522D9-5CF3-11CE-ADE5-00AA0044773D",
        about: "The dimensions of the cubes",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("DIMENSION_NAME", "xsd:string"),
            ("DIMENSION_UNIQUE_NAME", "xsd:string"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
            ("DIMENSION_VISIBILITY", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_HIERARCHIES",
        guid: "C8B522DA-5CF3-11CE-ADE5-00AA0044773D",
        about: "The hierarchies of the dimensions",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("DIMENSION_UNIQUE_NAME", "xsd:string"),
            ("HIERARCHY_NAME", "xsd:string"),
            ("HIERARCHY_UNIQUE_NAME", "xsd:string"),
            ("HIERARCHY_ORIGIN", "xsd:unsignedShort"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
            ("HIERARCHY_VISIBILITY", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_LEVELS",
        guid: "C8B522DB-5CF3-11CE-ADE5-00AA0044773D",
        about: "The levels of the hierarchies",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("DIMENSION_UNIQUE_NAME", "xsd:string"),
            ("HIERARCHY_UNIQUE_NAME", "xsd:string"),
            ("LEVEL_NAME", "xsd:string"),
            ("LEVEL_UNIQUE_NAME", "xsd:string"),
            ("LEVEL_ORIGIN", "xsd:unsignedShort"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
            ("LEVEL_VISIBILITY", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_MEASURES",
        guid: "C8B522DC-5CF3-11CE-ADE5-00AA0044773D",
        about: "The measures of the cubes",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("MEASURE_NAME", "xsd:string"),
            ("MEASURE_UNIQUE_NAME", "xsd:string"),
            ("MEASUREGROUP_NAME", "xsd:string"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
            ("MEASURE_VISIBILITY", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_PROPERTIES",
        guid: "C8B522DD-5CF3-11CE-ADE5-00AA0044773D",
        about: "None",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("DIMENSION_UNIQUE_NAME", "xsd:string"),
            ("HIERARCHY_UNIQUE_NAME", "xsd:string"),
            ("LEVEL_UNIQUE_NAME", "xsd:string"),
            ("MEMBER_UNIQUE_NAME", "xsd:string"),
            ("PROPERTY_TYPE", "xsd:short"),
            ("PROPERTY_NAME", "xsd:string"),
            ("PROPERTY_CONTENT_TYPE", "xsd:short"),
            ("PROPERTY_ORIGIN", "xsd:unsignedShort"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
            ("PROPERTY_VISIBILITY", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_MEMBERS",
        guid: "C8B522DE-5CF3-11CE-ADE5-00AA0044773D",
        about: "The members of the hierarchies",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("DIMENSION_UNIQUE_NAME", "xsd:string"),
            ("HIERARCHY_UNIQUE_NAME", "xsd:string"),
            ("LEVEL_UNIQUE_NAME", "xsd:string"),
            ("LEVEL_NUMBER", "xsd:unsignedInt"),
            ("MEMBER_NAME", "xsd:string"),
            ("MEMBER_UNIQUE_NAME", "xsd:string"),
            ("MEMBER_CAPTION", "xsd:string"),
            ("MEMBER_TYPE", "xsd:int"),
            ("TREE_OP", "xsd:int"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_FUNCTIONS",
        guid: "A07CCD07-8148-11D0-87BB-00C04FC33942",
        about: "None",
        restrictions: &[
            ("LIBRARY_NAME", "xsd:string"),
            ("INTERFACE_NAME", "xsd:string"),
            ("FUNCTION_NAME", "xsd:string"),
            ("ORIGIN", "xsd:int"),
        ],
    },
    Schema {
        name: "MDSCHEMA_ACTIONS",
        guid: "A07CCD08-8148-11D0-87BB-00C04FC33942",
        about: "None",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("ACTION_NAME", "xsd:string"),
            ("ACTION_TYPE", "xsd:int"),
            ("COORDINATE", "xsd:string"),
            ("COORDINATE_TYPE", "xsd:int"),
            ("INVOCATION", "xsd:int"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_SETS",
        guid: "A07CCD0B-8148-11D0-87BB-00C04FC33942",
        about: "None",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("SET_NAME", "xsd:string"),
            ("SCOPE", "xsd:int"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
            ("HIERARCHY_UNIQUE_NAME", "xsd:string"),
        ],
    },
    Schema {
        name: "MDSCHEMA_KPIS",
        guid: "2AE44109-ED3D-4842-B16F-B694D1CB0E3F",
        about: "None",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("MEASUREGROUP_NAME", "xsd:string"),
            ("KPI_NAME", "xsd:string"),
            ("CUBE_SOURCE", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_MEASUREGROUPS",
        guid: "E1625EBF-FA96-42FD-BEA6-DB90ADAFD96B",
        about: "One for each cube",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("MEASUREGROUP_NAME", "xsd:string"),
        ],
    },
    Schema {
        name: "MDSCHEMA_MEASUREGROUP_DIMENSIONS",
        guid: "A07CCD33-8148-11D0-87BB-00C04FC33942",
        about: "The dimensions of each cube's measures",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("CUBE_NAME", "xsd:string"),
            ("MEASUREGROUP_NAME", "xsd:string"),
            ("DIMENSION_UNIQUE_NAME", "xsd:string"),
            ("DIMENSION_VISIBILITY", "xsd:unsignedShort"),
        ],
    },
    Schema {
        name: "MDSCHEMA_INPUT_DATASOURCES",
        guid: "A07CCD32-8148-11D0-87BB-00C04FC33942",
        about: "None",
        restrictions: &[
            ("CATALOG_NAME", "xsd:string"),
            ("SCHEMA_NAME", "xsd:string"),
            ("DATASOURCE_NAME", "xsd:string"),
            ("DATASOURCE_TYPE", "xsd:string"),
        ],
    },
];

const DATASOURCES: &[(&str, &str)] = &[
    ("DataSourceName", STRING),
    ("DataSourceDescription", STRING),
    ("URL", STRING),
    ("DataSourceInfo", STRING),
    ("ProviderName", STRING),
    ("ProviderType", STRING),
    ("AuthenticationMode", STRING),
];

const PROPERTIES: &[(&str, &str)] = &[
    ("PropertyName", STRING),
    ("PropertyDescription", STRING),
    ("PropertyType", STRING),
    ("PropertyAccessType", STRING),
    ("IsRequired", BOOLEAN),
    ("Value", STRING),
];

const SCHEMA_ROWSETS: &[(&str, &str)] = &[
    ("SchemaName", STRING),
    ("SchemaGuid", UUID),
    ("Restrictions", RESTRICTIONS),
    ("Description", STRING),
    ("RestrictionsMask", "xsd:unsignedLong"),
];

const LITERALS: &[(&str, &str)] = &[
    ("LiteralName", STRING),
    ("LiteralValue", STRING),
    ("LiteralInvalidChars", STRING),
    ("LiteralInvalidStartingChars", STRING),
    ("LiteralMaxLength", INT),
    ("LiteralNameEnumValue", INT),
];

const CATALOGS: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("DESCRIPTION", STRING),
    ("ROLES", STRING),
    ("DATE_MODIFIED", TIME),
];

const CUBES: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("CUBE_TYPE", STRING),
    ("CUBE_GUID", UUID),
    ("CREATED_ON", TIME),
    ("LAST_SCHEMA_UPDATE", TIME),
    ("SCHEMA_UPDATED_BY", STRING),
    ("LAST_DATA_UPDATE", TIME),
    ("DATA_UPDATED_BY", STRING),
    ("DESCRIPTION", STRING),
    ("IS_DRILLTHROUGH_ENABLED", BOOLEAN),
    ("IS_LINKABLE", BOOLEAN),
    ("IS_WRITE_ENABLED", BOOLEAN),
    ("IS_SQL_ENABLED", BOOLEAN),
    ("CUBE_CAPTION", STRING),
    ("BASE_CUBE_NAME", STRING),
    ("CUBE_SOURCE", SHORT),
    ("PREFERRED_QUERY_PATTERNS", SHORT),
];

const DIMENSIONS: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("DIMENSION_NAME", STRING),
    ("DIMENSION_UNIQUE_NAME", STRING),
    ("DIMENSION_GUID", UUID),
    ("DIMENSION_CAPTION", STRING),
    ("DIMENSION_ORDINAL", UNSIGNED),
    ("DIMENSION_TYPE", "xsd:short"),
    ("DIMENSION_CARDINALITY", UNSIGNED),
    ("DEFAULT_HIERARCHY", STRING),
    ("DESCRIPTION", STRING),
    ("IS_VIRTUAL", BOOLEAN),
    ("IS_READWRITE", BOOLEAN),
    ("DIMENSION_UNIQUE_SETTINGS", INT),
    ("DIMENSION_MASTER_UNIQUE_NAME", STRING),
    ("DIMENSION_IS_VISIBLE", BOOLEAN),
];

const HIERARCHIES: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("DIMENSION_UNIQUE_NAME", STRING),
    ("HIERARCHY_NAME", STRING),
    ("HIERARCHY_UNIQUE_NAME", STRING),
    ("HIERARCHY_GUID", UUID),
    ("HIERARCHY_CAPTION", STRING),
    ("DIMENSION_TYPE", "xsd:short"),
    ("HIERARCHY_CARDINALITY", UNSIGNED),
    ("DEFAULT_MEMBER", STRING),
    ("ALL_MEMBER", STRING),
    ("DESCRIPTION", STRING),
    ("STRUCTURE", "xsd:short"),
    ("IS_VIRTUAL", BOOLEAN),
    ("IS_READWRITE", BOOLEAN),
    ("DIMENSION_UNIQUE_SETTINGS", INT),
    ("DIMENSION_MASTER_UNIQUE_NAME", STRING),
    ("DIMENSION_IS_VISIBLE", BOOLEAN),
    ("HIERARCHY_ORDINAL", UNSIGNED),
    ("DIMENSION_IS_SHARED", BOOLEAN),
    ("HIERARCHY_IS_VISIBLE", BOOLEAN),
    ("HIERARCHY_ORIGIN", SHORT),
    ("HIERARCHY_DISPLAY_FOLDER", STRING),
    ("INSTANCE_SELECTION", SHORT),
    ("GROUPING_BEHAVIOR", "xsd:short"),
    ("STRUCTURE_TYPE", STRING),
];

const LEVELS: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("DIMENSION_UNIQUE_NAME", STRING),
    ("HIERARCHY_UNIQUE_NAME", STRING),
    ("LEVEL_NAME", STRING),
    ("LEVEL_UNIQUE_NAME", STRING),
    ("LEVEL_GUID", UUID),
    ("LEVEL_CAPTION", STRING),
    ("LEVEL_NUMBER", UNSIGNED),
    ("LEVEL_CARDINALITY", UNSIGNED),
    ("LEVEL_TYPE", INT),
    ("DESCRIPTION", STRING),
    ("CUSTOM_ROLLUP_SETTINGS", INT),
    ("LEVEL_UNIQUE_SETTINGS", INT),
    ("LEVEL_IS_VISIBLE", BOOLEAN),
    ("LEVEL_ORDERING_PROPERTY", STRING),
    ("LEVEL_DBTYPE", INT),
    ("LEVEL_MASTER_UNIQUE_NAME", STRING),
    ("LEVEL_NAME_SQL_COLUMN_NAME", STRING),
    ("LEVEL_KEY_SQL_COLUMN_NAME", STRING),
    ("LEVEL_UNIQUE_NAME_SQL_COLUMN_NAME", STRING),
    ("LEVEL_ATTRIBUTE_HIERARCHY_NAME", STRING),
    ("LEVEL_KEY_CARDINALITY", SHORT),
    ("LEVEL_ORIGIN", SHORT),
];

const MEASURES: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("MEASURE_NAME", STRING),
    ("MEASURE_UNIQUE_NAME", STRING),
    ("MEASURE_CAPTION", STRING),
    ("MEASURE_GUID", UUID),
    ("MEASURE_AGGREGATOR", INT),
    ("DATA_TYPE", SHORT),
    ("NUMERIC_PRECISION", SHORT),
    ("NUMERIC_SCALE", "xsd:short"),
    ("MEASURE_UNITS", STRING),
    ("DESCRIPTION", STRING),
    ("EXPRESSION", STRING),
    ("MEASURE_IS_VISIBLE", BOOLEAN),
    ("LEVELS_LIST", STRING),
    ("MEASURE_NAME_SQL_COLUMN_NAME", STRING),
    ("MEASURE_UNQUALIFIED_CAPTION", STRING),
    ("MEASUREGROUP_NAME", STRING),
    ("MEASURE_DISPLAY_FOLDER", STRING),
    ("DEFAULT_FORMAT_STRING", STRING),
];

const MEASUREGROUPS: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("MEASUREGROUP_NAME", STRING),
    ("DESCRIPTION", STRING),
    ("IS_WRITE_ENABLED", BOOLEAN),
    ("MEASUREGROUP_CAPTION", STRING),
];

const MEASUREGROUP_DIMENSIONS: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("MEASUREGROUP_NAME", STRING),
    ("MEASUREGROUP_CARDINALITY", STRING),
    ("DIMENSION_UNIQUE_NAME", STRING),
    ("DIMENSION_CARDINALITY", STRING),
    ("DIMENSION_IS_VISIBLE", BOOLEAN),
    ("DIMENSION_IS_FACT_DIMENSION", BOOLEAN),
    ("DIMENSION_PATH", STRING),
    ("DIMENSION_GRANULARITY", STRING),
];

const MEMBERS: &[(&str, &str)] = &[
    ("CATALOG_NAME", STRING),
    ("SCHEMA_NAME", STRING),
    ("CUBE_NAME", STRING),
    ("DIMENSION_UNIQUE_NAME", STRING),
    ("HIERARCHY_UNIQUE_NAME", STRING),
    ("LEVEL_UNIQUE_NAME", STRING),
    ("LEVEL_NUMBER", UNSIGNED),
    ("MEMBER_ORDINAL", UNSIGNED),
    ("MEMBER_NAME", STRING),
    ("MEMBER_UNIQUE_NAME", STRING),
    ("MEMBER_TYPE", INT),
    ("MEMBER_GUID", UUID),
    ("MEMBER_CAPTION", STRING),
    ("CHILDREN_CARDINALITY", UNSIGNED),
    ("PARENT_LEVEL", UNSIGNED),
    ("PARENT_UNIQUE_NAME", STRING),
    ("PARENT_COUNT", UNSIGNED),
    ("DESCRIPTION", STRING),
    ("EXPRESSION", STRING),
    ("MEMBER_KEY", STRING),
    ("IS_PLACEHOLDERMEMBER", BOOLEAN),
    ("IS_DATAMEMBER", BOOLEAN),
    ("SCOPE", INT),
];

/// The columns of a rowset in `SCHEMAS` described as "None", which has no rows.
///
/// NOTE: Excel binds such a rowset's columns by name even when it has no rows, and
/// gives up on a cube if one is missing.
fn empty(kind: &str) -> Option<&'static [(&'static str, &'static str)]> {
    const S: &str = "xsd:short";
    Some(match kind {
        "DISCOVER_ENUMERATORS" => &[
            ("EnumName", STRING),
            ("EnumDescription", STRING),
            ("EnumType", STRING),
            ("ElementName", STRING),
            ("ElementDescription", STRING),
            ("ElementValue", STRING),
        ],
        "DISCOVER_KEYWORDS" => &[("Keyword", STRING)],
        "DISCOVER_INSTANCES" => &[
            ("INSTANCE_NAME", STRING),
            ("INSTANCE_PORT_NUMBER", STRING),
            ("INSTANCE_STATE", INT),
        ],
        "DISCOVER_XML_METADATA" => &[("METADATA", STRING)],
        "DBSCHEMA_TABLES" => &[
            ("TABLE_CATALOG", STRING),
            ("TABLE_SCHEMA", STRING),
            ("TABLE_NAME", STRING),
            ("TABLE_TYPE", STRING),
            ("TABLE_GUID", UUID),
            ("DESCRIPTION", STRING),
            ("TABLE_PROPID", UNSIGNED),
            ("DATE_CREATED", TIME),
            ("DATE_MODIFIED", TIME),
        ],
        "DBSCHEMA_COLUMNS" => &[
            ("TABLE_CATALOG", STRING),
            ("TABLE_SCHEMA", STRING),
            ("TABLE_NAME", STRING),
            ("COLUMN_NAME", STRING),
            ("COLUMN_GUID", UUID),
            ("COLUMN_PROPID", UNSIGNED),
            ("ORDINAL_POSITION", UNSIGNED),
            ("COLUMN_HAS_DEFAULT", BOOLEAN),
            ("COLUMN_DEFAULT", STRING),
            ("COLUMN_FLAGS", UNSIGNED),
            ("IS_NULLABLE", BOOLEAN),
            ("DATA_TYPE", SHORT),
            ("TYPE_GUID", UUID),
            ("CHARACTER_MAXIMUM_LENGTH", UNSIGNED),
            ("CHARACTER_OCTET_LENGTH", UNSIGNED),
            ("NUMERIC_PRECISION", SHORT),
            ("NUMERIC_SCALE", S),
            ("DATETIME_PRECISION", UNSIGNED),
            ("CHARACTER_SET_CATALOG", STRING),
            ("CHARACTER_SET_SCHEMA", STRING),
            ("CHARACTER_SET_NAME", STRING),
            ("COLLATION_CATALOG", STRING),
            ("COLLATION_SCHEMA", STRING),
            ("COLLATION_NAME", STRING),
            ("DOMAIN_CATALOG", STRING),
            ("DOMAIN_SCHEMA", STRING),
            ("DOMAIN_NAME", STRING),
            ("DESCRIPTION", STRING),
            ("COLUMN_OLAP_TYPE", STRING),
        ],
        "MDSCHEMA_PROPERTIES" => &[
            ("CATALOG_NAME", STRING),
            ("SCHEMA_NAME", STRING),
            ("CUBE_NAME", STRING),
            ("DIMENSION_UNIQUE_NAME", STRING),
            ("HIERARCHY_UNIQUE_NAME", STRING),
            ("LEVEL_UNIQUE_NAME", STRING),
            ("MEMBER_UNIQUE_NAME", STRING),
            ("PROPERTY_TYPE", S),
            ("PROPERTY_NAME", STRING),
            ("PROPERTY_CAPTION", STRING),
            ("DATA_TYPE", SHORT),
            ("CHARACTER_MAXIMUM_LENGTH", UNSIGNED),
            ("CHARACTER_OCTET_LENGTH", UNSIGNED),
            ("NUMERIC_PRECISION", SHORT),
            ("NUMERIC_SCALE", S),
            ("DESCRIPTION", STRING),
            ("PROPERTY_CONTENT_TYPE", S),
            ("SQL_COLUMN_NAME", STRING),
            ("LANGUAGE", SHORT),
            ("PROPERTY_ORIGIN", SHORT),
            ("PROPERTY_ATTRIBUTE_HIERARCHY_NAME", STRING),
            ("PROPERTY_CARDINALITY", STRING),
            ("MIME_TYPE", STRING),
            ("PROPERTY_IS_VISIBLE", BOOLEAN),
        ],
        "MDSCHEMA_SETS" => &[
            ("CATALOG_NAME", STRING),
            ("SCHEMA_NAME", STRING),
            ("CUBE_NAME", STRING),
            ("SET_NAME", STRING),
            ("SCOPE", INT),
            ("DESCRIPTION", STRING),
            ("EXPRESSION", STRING),
            ("DIMENSIONS", STRING),
            ("SET_CAPTION", STRING),
            ("SET_DISPLAY_FOLDER", STRING),
            ("SET_EVALUATION_CONTEXT", INT),
        ],
        "MDSCHEMA_KPIS" => &[
            ("CATALOG_NAME", STRING),
            ("SCHEMA_NAME", STRING),
            ("CUBE_NAME", STRING),
            ("MEASUREGROUP_NAME", STRING),
            ("KPI_NAME", STRING),
            ("KPI_CAPTION", STRING),
            ("KPI_DESCRIPTION", STRING),
            ("KPI_DISPLAY_FOLDER", STRING),
            ("KPI_VALUE", STRING),
            ("KPI_GOAL", STRING),
            ("KPI_STATUS", STRING),
            ("KPI_TREND", STRING),
            ("KPI_STATUS_GRAPHIC", STRING),
            ("KPI_TREND_GRAPHIC", STRING),
            ("KPI_WEIGHT", STRING),
            ("KPI_CURRENT_TIME_MEMBER", STRING),
            ("KPI_PARENT_KPI_NAME", STRING),
            ("SCOPE", INT),
            ("ANNOTATIONS", STRING),
        ],
        "MDSCHEMA_FUNCTIONS" => &[
            ("FUNCTION_NAME", STRING),
            ("DESCRIPTION", STRING),
            ("PARAMETER_LIST", STRING),
            ("RETURN_TYPE", INT),
            ("ORIGIN", INT),
            ("INTERFACE_NAME", STRING),
            ("LIBRARY_NAME", STRING),
            ("DLL_NAME", STRING),
            ("HELP_FILE", STRING),
            ("HELP_CONTEXT", INT),
            ("OBJECT", STRING),
            ("CAPTION", STRING),
        ],
        "MDSCHEMA_ACTIONS" => &[
            ("CATALOG_NAME", STRING),
            ("SCHEMA_NAME", STRING),
            ("CUBE_NAME", STRING),
            ("ACTION_NAME", STRING),
            ("ACTION_TYPE", INT),
            ("COORDINATE", STRING),
            ("COORDINATE_TYPE", INT),
            ("ACTION_CAPTION", STRING),
            ("DESCRIPTION", STRING),
            ("CONTENT", STRING),
            ("APPLICATION", STRING),
            ("INVOCATION", INT),
        ],
        "MDSCHEMA_INPUT_DATASOURCES" => &[
            ("CATALOG_NAME", STRING),
            ("SCHEMA_NAME", STRING),
            ("DATASOURCE_NAME", STRING),
            ("DATASOURCE_TYPE", STRING),
            ("CREATED_ON", TIME),
            ("LAST_SCHEMA_UPDATE", TIME),
            ("DESCRIPTION", STRING),
            ("TIMEOUT", UNSIGNED),
        ],
        _ => return None,
    })
}

/// What a request asks of `discover()`.
pub struct Asked<'a> {
    pub kind: &'a str,
    pub restrictions: &'a [(String, Vec<String>)],
    pub catalog: &'a str,
    pub cubes: &'a [Cube],
    pub facts: &'a dyn Facts,
}

/// The value of the property `name` of the server, and its type, or none for one hawk
/// does not have.
fn property(name: &str, catalog: &str) -> Option<(&'static str, String)> {
    let text = |value: &str| Some(("string", value.to_string()));
    match name {
        "ProviderName" => text("hawk"),
        "ProviderVersion" | "DBMSVersion" => text("13.0.0.0"),
        "Catalog" => text(catalog),
        "DataSourceInfo" => text("hawk"),
        "Content" => text("SchemaData"),
        "Format" => text("Native"),
        "AxisFormat" => text("TupleFormat"),
        "LocaleIdentifier" => Some(("int", "1033".to_string())),
        "StateSupport" => text("Sessions"),
        "Timeout" => Some(("int", "0".to_string())),
        "MdpropMdxSubqueries" => Some(("int", "15".to_string())),
        "MdpropMdxDrillFunctions" => Some(("int", "3".to_string())),
        "MdpropMdxNamedSets" => Some(("int", "0".to_string())),
        "ShowHiddenCubes" => Some(("boolean", "false".to_string())),
        "MaximumRows" => Some(("int", "0".to_string())),
        "BeginRange" | "EndRange" => Some(("int", "-1".to_string())),
        _ => None,
    }
}

/// The properties DISCOVER_PROPERTIES lists when no restriction names some.
const LISTED: [&str; 15] = [
    "ProviderName",
    "ProviderVersion",
    "DBMSVersion",
    "Catalog",
    "DataSourceInfo",
    "Content",
    "Format",
    "AxisFormat",
    "LocaleIdentifier",
    "StateSupport",
    "Timeout",
    "MdpropMdxSubqueries",
    "MdpropMdxDrillFunctions",
    "MdpropMdxNamedSets",
    "ShowHiddenCubes",
];

fn some(text: impl Into<String>) -> Option<String> {
    Some(text.into())
}

fn yes(value: bool) -> Option<String> {
    some(if value { "true" } else { "false" })
}

/// The restriction on `column`, if the request has one.
fn restriction<'a>(asked: &'a Asked<'_>, column: &str) -> Option<&'a [String]> {
    asked
        .restrictions
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(column))
        .map(|(_, values)| values.as_slice())
}

/// Whether `value` passes the restriction on `column`, if there is one.
fn passes(asked: &Asked<'_>, column: &str, value: &str) -> bool {
    restriction(asked, column).is_none_or(|values| values.iter().any(|wanted| wanted.eq_ignore_ascii_case(value)))
}

/// The rowset `asked.kind`, with its restrictions applied.
pub fn discover(asked: &Asked<'_>) -> Result<Rowset> {
    let mut rowset = match asked.kind {
        "DISCOVER_DATASOURCES" => Rowset {
            columns: DATASOURCES,
            rows: vec![vec![
                some("hawk"),
                some("hawk"),
                None,
                some("hawk"),
                some("hawk"),
                some("MDP"),
                some("Unauthenticated"),
            ]],
        },
        "DISCOVER_PROPERTIES" => {
            let names: Vec<String> = match restriction(asked, "PropertyName") {
                Some(names) => names.to_vec(),
                None => LISTED.iter().map(|name| name.to_string()).collect(),
            };
            let rows = names
                .iter()
                .filter_map(|name| {
                    let (kind, value) = property(name, asked.catalog)?;
                    Some(vec![
                        some(name.as_str()),
                        some(name.as_str()),
                        some(kind),
                        some("Read"),
                        yes(false),
                        some(value),
                    ])
                })
                .collect();
            return Ok(Rowset {
                columns: PROPERTIES,
                rows,
            });
        }
        "DISCOVER_SCHEMA_ROWSETS" => Rowset {
            columns: SCHEMA_ROWSETS,
            rows: SCHEMAS
                .iter()
                .map(|schema| {
                    vec![
                        some(schema.name),
                        some(schema.guid),
                        some(restrictions(schema.restrictions)),
                        some(schema.about),
                        some(((1u64 << schema.restrictions.len()) - 1).to_string()),
                    ]
                })
                .collect(),
        },
        "DISCOVER_LITERALS" => {
            let literal = |name: &str, value: &str, invalid: &str, number: i32| {
                vec![
                    some(name),
                    some(value),
                    some(invalid),
                    None,
                    some("-1"),
                    some(number.to_string()),
                ]
            };
            Rowset {
                columns: LITERALS,
                rows: vec![
                    literal("DBLITERAL_CATALOG_NAME", "", ".", 2),
                    literal("DBLITERAL_CATALOG_SEPARATOR", ".", "", 3),
                    literal("DBLITERAL_COLUMN_ALIAS", "", "'\"[]", 5),
                    literal("DBLITERAL_COLUMN_NAME", "", ".", 6),
                    literal("DBLITERAL_CORRELATION_NAME", "", "'\"[]", 7),
                    literal("DBLITERAL_CUBE_NAME", "", ".", 21),
                    literal("DBLITERAL_DIMENSION_NAME", "", ".", 22),
                    literal("DBLITERAL_HIERARCHY_NAME", "", ".", 23),
                    literal("DBLITERAL_LEVEL_NAME", "", ".", 24),
                    literal("DBLITERAL_MEMBER_NAME", "", ".", 25),
                    literal("DBLITERAL_PROPERTY_NAME", "", ".", 26),
                    literal("DBLITERAL_QUOTE_PREFIX", "[", "", 15),
                    literal("DBLITERAL_QUOTE_SUFFIX", "]", "", 28),
                ],
            }
        }
        "DBSCHEMA_CATALOGS" => Rowset {
            columns: CATALOGS,
            rows: vec![vec![some(asked.catalog), None, None, None]],
        },
        "MDSCHEMA_CUBES" => cubes(asked),
        "MDSCHEMA_DIMENSIONS" => dimensions(asked)?,
        "MDSCHEMA_HIERARCHIES" => hierarchies(asked)?,
        "MDSCHEMA_LEVELS" => levels(asked)?,
        "MDSCHEMA_MEASURES" => measures(asked),
        "MDSCHEMA_MEASUREGROUPS" => Rowset {
            columns: MEASUREGROUPS,
            rows: asked
                .cubes
                .iter()
                .map(|cube| {
                    let names = names(asked, &cube.name);
                    vec![
                        names[0].clone(),
                        names[1].clone(),
                        names[2].clone(),
                        some(&cube.name),
                        None,
                        yes(false),
                        some(&cube.name),
                    ]
                })
                .collect(),
        },
        "MDSCHEMA_MEASUREGROUP_DIMENSIONS" => {
            let mut rows = Vec::new();
            for cube in asked.cubes {
                for dimension in &cube.dimensions {
                    let names = names(asked, &cube.name);
                    rows.push(vec![
                        names[0].clone(),
                        names[1].clone(),
                        names[2].clone(),
                        some(&cube.name),
                        some("ONE"),
                        some(dimension.unique()),
                        some("MANY"),
                        yes(true),
                        yes(false),
                        None,
                        dimension.hierarchies.first().map(Hierarchy::unique),
                    ]);
                }
            }
            Rowset {
                columns: MEASUREGROUP_DIMENSIONS,
                rows,
            }
        }
        "MDSCHEMA_MEMBERS" => return members(asked),
        kind => match empty(kind) {
            Some(columns) => Rowset {
                columns,
                rows: Vec::new(),
            },
            None => bail!("hawk has no rowset called {kind}"),
        },
    };
    let columns = rowset.columns;
    rowset.rows.retain(|row| {
        columns.iter().zip(row).all(|((name, _), value)| match value {
            Some(value) => passes(asked, name, value),
            None => restriction(asked, name).is_none(),
        })
    });
    Ok(rowset)
}

/// The XML of the `Restrictions` of a row of `DISCOVER_SCHEMA_ROWSETS`, an element for
/// each column with its name and type.
fn restrictions(columns: &[(&str, &str)]) -> String {
    columns
        .iter()
        .map(|(name, kind)| format!("<Restrictions><Name>{name}</Name><Type>{kind}</Type></Restrictions>"))
        .collect()
}

/// The catalog, schema and cube columns of a row of `cube`.
fn names(asked: &Asked<'_>, cube: &str) -> [Option<String>; 3] {
    [some(asked.catalog), None, some(cube)]
}

fn cubes(asked: &Asked<'_>) -> Rowset {
    let rows = asked
        .cubes
        .iter()
        .map(|cube| {
            let [catalog, schema, name] = names(asked, &cube.name);
            vec![
                catalog,
                schema,
                name,
                some("CUBE"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                yes(false),
                yes(false),
                yes(false),
                yes(false),
                some(&cube.name),
                None,
                some("1"),
                some("0"),
            ]
        })
        .collect();
    Rowset { columns: CUBES, rows }
}

/// The number of members of `hierarchy` below its `All` member.
fn count(asked: &Asked<'_>, cube: &Cube, hierarchy: &Hierarchy) -> Result<usize> {
    Ok(asked.facts.members(cube, hierarchy)?.len())
}

fn dimensions(asked: &Asked<'_>) -> Result<Rowset> {
    let mut rows = Vec::new();
    for cube in asked.cubes {
        let [catalog, schema, name] = names(asked, &cube.name);
        rows.push(vec![
            catalog.clone(),
            schema.clone(),
            name.clone(),
            some("Measures"),
            some("[Measures]"),
            None,
            some("Measures"),
            some("0"),
            some("2"),
            some(cube.measures.len().to_string()),
            some("[Measures]"),
            None,
            yes(false),
            yes(false),
            some("0"),
            None,
            yes(true),
        ]);
        for (ordinal, dimension) in cube.dimensions.iter().enumerate() {
            let first = dimension.hierarchies.first().map(Hierarchy::unique);
            let mut most = 0;
            for hierarchy in &dimension.hierarchies {
                most = most.max(count(asked, cube, hierarchy)?);
            }
            rows.push(vec![
                catalog.clone(),
                schema.clone(),
                name.clone(),
                some(&dimension.name),
                some(dimension.unique()),
                None,
                some(&dimension.name),
                some((ordinal + 1).to_string()),
                some(if dimension.time { "1" } else { "3" }),
                some((most + 1).to_string()),
                first,
                None,
                yes(false),
                yes(false),
                some("0"),
                None,
                yes(true),
            ]);
        }
    }
    Ok(Rowset {
        columns: DIMENSIONS,
        rows,
    })
}

fn hierarchies(asked: &Asked<'_>) -> Result<Rowset> {
    let mut rows = Vec::new();
    for cube in asked.cubes {
        let [catalog, schema, name] = names(asked, &cube.name);
        let first = cube.measures.first().map(|measure| measure.unique());
        let mut row = |dimension: String,
                       hierarchy: String,
                       unique: String,
                       kind: &str,
                       all: Option<String>,
                       default: Option<String>,
                       cardinality: usize,
                       ordinal: usize| {
            rows.push(vec![
                catalog.clone(),
                schema.clone(),
                name.clone(),
                some(dimension),
                some(&hierarchy),
                some(unique),
                None,
                some(&hierarchy),
                some(kind),
                some(cardinality.to_string()),
                default,
                all,
                None,
                some("0"),
                yes(false),
                yes(false),
                some("0"),
                None,
                yes(true),
                some(ordinal.to_string()),
                yes(true),
                yes(true),
                some(if kind == "2" { "6" } else { "2" }),
                None,
                some("0"),
                some("1"),
                some("Natural"),
            ]);
        };
        row(
            "[Measures]".to_string(),
            "Measures".to_string(),
            "[Measures]".to_string(),
            "2",
            None,
            first,
            cube.measures.len(),
            0,
        );
        let hierarchies = cube.dimensions.iter().flat_map(|dimension| {
            dimension
                .hierarchies
                .iter()
                .map(move |hierarchy| (dimension, hierarchy))
        });
        for (ordinal, (dimension, hierarchy)) in hierarchies.enumerate() {
            let cardinality = count(asked, cube, hierarchy)? + 1;
            row(
                dimension.unique(),
                hierarchy.name.clone(),
                hierarchy.unique(),
                if dimension.time { "1" } else { "3" },
                some(hierarchy.all()),
                some(hierarchy.all()),
                cardinality,
                ordinal + 1,
            );
        }
    }
    Ok(Rowset {
        columns: HIERARCHIES,
        rows,
    })
}

fn levels(asked: &Asked<'_>) -> Result<Rowset> {
    let mut rows = Vec::new();
    for cube in asked.cubes {
        let [catalog, schema, name] = names(asked, &cube.name);
        let mut row = |dimension: String,
                       hierarchy: String,
                       level: String,
                       unique: String,
                       number: u32,
                       kind: &str,
                       cardinality: usize,
                       origin: &str| {
            rows.push(vec![
                catalog.clone(),
                schema.clone(),
                name.clone(),
                some(dimension),
                some(hierarchy),
                some(&level),
                some(unique),
                None,
                some(&level),
                some(number.to_string()),
                some(cardinality.to_string()),
                some(kind),
                None,
                some("0"),
                some("0"),
                yes(true),
                None,
                some("130"),
                None,
                None,
                None,
                None,
                None,
                some("1"),
                some(origin),
            ]);
        };
        row(
            "[Measures]".to_string(),
            "[Measures]".to_string(),
            "MeasuresLevel".to_string(),
            "[Measures].[MeasuresLevel]".to_string(),
            0,
            "0",
            cube.measures.len(),
            "0",
        );
        for dimension in &cube.dimensions {
            for hierarchy in &dimension.hierarchies {
                let cardinality = count(asked, cube, hierarchy)?;
                row(
                    dimension.unique(),
                    hierarchy.unique(),
                    "(All)".to_string(),
                    hierarchy.all_level(),
                    0,
                    "1",
                    1,
                    "0",
                );
                row(
                    dimension.unique(),
                    hierarchy.unique(),
                    hierarchy.name.clone(),
                    hierarchy.level(),
                    1,
                    "0",
                    cardinality,
                    "2",
                );
            }
        }
    }
    Ok(Rowset { columns: LEVELS, rows })
}

/// The `MEASURE_AGGREGATOR` of an aggregate, as Analysis Services numbers them.
fn aggregator(kind: &crate::group::Kind) -> &'static str {
    use crate::group::Kind;
    match kind {
        Kind::Sum => "1",
        Kind::Count => "2",
        Kind::Min => "3",
        Kind::Max => "4",
        Kind::Avg => "5",
        Kind::CountDistinct => "8",
        _ => "0",
    }
}

fn measures(asked: &Asked<'_>) -> Rowset {
    let mut rows = Vec::new();
    for cube in asked.cubes {
        let [catalog, schema, name] = names(asked, &cube.name);
        for measure in &cube.measures {
            rows.push(vec![
                catalog.clone(),
                schema.clone(),
                name.clone(),
                some(&measure.name),
                some(measure.unique()),
                some(&measure.name),
                None,
                some(aggregator(&measure.kind)),
                some("5"),
                some("16"),
                some("-1"),
                None,
                None,
                None,
                yes(true),
                None,
                None,
                some(&measure.name),
                some(&cube.name),
                None,
                None,
            ]);
        }
    }
    Rowset {
        columns: MEASURES,
        rows,
    }
}

/// A member of a hierarchy, as `MDSCHEMA_MEMBERS` lists it.
#[derive(Clone, PartialEq)]
enum Listed {
    All,
    Key(String),
}

fn members(asked: &Asked<'_>) -> Result<Rowset> {
    let tree = match restriction(asked, "TREE_OP") {
        Some(values) => values.first().and_then(|value| value.parse::<u32>().ok()),
        None => None,
    };
    let of = match tree {
        Some(_) => restriction(asked, "MEMBER_UNIQUE_NAME")
            .and_then(|names| names.first())
            .cloned(),
        None => None,
    };
    let mut rows = Vec::new();
    for cube in asked.cubes {
        if !passes(asked, "CUBE_NAME", &cube.name) {
            continue;
        }
        let [catalog, schema, name] = names(asked, &cube.name);
        let row = |dimension: String,
                   hierarchy: String,
                   level: String,
                   number: u32,
                   ordinal: usize,
                   member: String,
                   unique: String,
                   kind: &str,
                   children: usize,
                   parent: Option<String>| {
            vec![
                catalog.clone(),
                schema.clone(),
                name.clone(),
                some(dimension),
                some(hierarchy),
                some(level),
                some(number.to_string()),
                some(ordinal.to_string()),
                some(&member),
                some(unique),
                some(kind),
                None,
                some(&member),
                some(children.to_string()),
                some(number.saturating_sub(1).to_string()),
                parent.clone(),
                some(if parent.is_some() { "1" } else { "0" }),
                None,
                None,
                some(member),
                yes(false),
                yes(false),
                some("0"),
            ]
        };
        if passes(asked, "DIMENSION_UNIQUE_NAME", "[Measures]") && passes(asked, "HIERARCHY_UNIQUE_NAME", "[Measures]")
        {
            for (ordinal, measure) in cube.measures.iter().enumerate() {
                if let Some(of) = &of {
                    if !(tree.unwrap_or(0) & tree::SELF != 0 && of.eq_ignore_ascii_case(&measure.unique())) {
                        continue;
                    }
                }
                rows.push(row(
                    "[Measures]".to_string(),
                    "[Measures]".to_string(),
                    "[Measures].[MeasuresLevel]".to_string(),
                    0,
                    ordinal,
                    measure.name.clone(),
                    measure.unique(),
                    "3",
                    0,
                    None,
                ));
            }
        }
        for dimension in &cube.dimensions {
            for hierarchy in &dimension.hierarchies {
                let named = passes(asked, "DIMENSION_UNIQUE_NAME", &dimension.unique())
                    && passes(asked, "HIERARCHY_UNIQUE_NAME", &hierarchy.unique());
                let level_one =
                    passes(asked, "LEVEL_UNIQUE_NAME", &hierarchy.level()) && passes(asked, "LEVEL_NUMBER", "1");
                let level_all =
                    passes(asked, "LEVEL_UNIQUE_NAME", &hierarchy.all_level()) && passes(asked, "LEVEL_NUMBER", "0");
                if !named || !(level_one || level_all || tree.is_some()) {
                    continue;
                }
                let keys = asked.facts.members(cube, hierarchy)?;
                let mut listed = vec![Listed::All];
                listed.extend(keys.iter().cloned().map(Listed::Key));
                if let (Some(bits), Some(of)) = (tree, &of) {
                    let target = if of.eq_ignore_ascii_case(&hierarchy.all()) {
                        Some(Listed::All)
                    } else {
                        keys.iter()
                            .find(|key| of.eq_ignore_ascii_case(&hierarchy.member(key)))
                            .map(|key| Listed::Key(key.clone()))
                    };
                    let Some(target) = target else { continue };
                    listed.retain(|member| {
                        let is_self = *member == target;
                        let child = target == Listed::All && *member != Listed::All;
                        let parent = target != Listed::All && *member == Listed::All;
                        let sibling = !is_self && target != Listed::All && *member != Listed::All;
                        (bits & tree::SELF != 0 && is_self)
                            || (bits & (tree::CHILDREN | tree::DESCENDANTS) != 0 && child)
                            || (bits & (tree::PARENT | tree::ANCESTORS) != 0 && parent)
                            || (bits & tree::SIBLINGS != 0 && sibling)
                    });
                }
                for (ordinal, member) in listed.into_iter().enumerate() {
                    let entry = match member {
                        Listed::All => row(
                            dimension.unique(),
                            hierarchy.unique(),
                            hierarchy.all_level(),
                            0,
                            ordinal,
                            "All".to_string(),
                            hierarchy.all(),
                            "2",
                            keys.len(),
                            None,
                        ),
                        Listed::Key(key) => row(
                            dimension.unique(),
                            hierarchy.unique(),
                            hierarchy.level(),
                            1,
                            ordinal,
                            key.clone(),
                            hierarchy.member(&key),
                            "1",
                            0,
                            some(hierarchy.all()),
                        ),
                    };
                    rows.push(entry);
                }
            }
        }
    }
    let skipped = ["TREE_OP", "MEMBER_UNIQUE_NAME"];
    let kept: Vec<(String, Vec<String>)> = asked
        .restrictions
        .iter()
        .filter(|(name, _)| tree.is_none() || !skipped.iter().any(|skip| name.eq_ignore_ascii_case(skip)))
        .cloned()
        .collect();
    let restricted = Asked {
        restrictions: &kept,
        ..*asked
    };
    rows.retain(|row| {
        MEMBERS.iter().zip(row).all(|((name, _), value)| match value {
            Some(value) => passes(&restricted, name, value),
            None => restriction(&restricted, name).is_none(),
        })
    });
    Ok(Rowset { columns: MEMBERS, rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_empty_rowset_has_its_columns() {
        for schema in SCHEMAS.iter().filter(|schema| schema.about == "None") {
            assert!(empty(schema.name).is_some(), "{} has no columns", schema.name);
        }
        let sets = empty("MDSCHEMA_SETS").unwrap();
        assert!(sets.iter().any(|(name, _)| *name == "SET_DISPLAY_FOLDER"));
    }
}
