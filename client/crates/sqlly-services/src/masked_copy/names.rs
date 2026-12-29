//! Word lists for fake values. Common given and family names, invented street
//! and place names: nothing here is taken from a real data set.

pub const FIRST: &[&str] = &[
    "Aaron", "Ada", "Adrian", "Aisha", "Alan", "Alice", "Amara", "Amir", "Amy", "Ana", "Andre",
    "Anita", "Anton", "Ariel", "Arthur", "Astrid", "Ben", "Bianca", "Boris", "Bruno", "Camila",
    "Carl", "Carmen", "Cecilia", "Chen", "Clara", "Colin", "Cora", "Dana", "Daniel", "Daria",
    "David", "Dennis", "Diana", "Diego", "Dina", "Edgar", "Elena", "Elias", "Elsa", "Emil", "Emma",
    "Eric", "Esther", "Eva", "Fatima", "Felix", "Fiona", "Frank", "Freya", "Gabriel", "Gina",
    "Grace", "Greta", "Hana", "Hannah", "Hassan", "Helen", "Henry", "Hugo", "Ida", "Igor", "Imran",
    "Ingrid", "Irene", "Isaac", "Ivan", "Ivy", "Jacob", "Jana", "Jasmine", "Joel", "Jonas",
    "Judith", "Julia", "Kamal", "Karen", "Karl", "Keiko", "Kenji", "Kira", "Lars", "Laura", "Leah",
    "Leo", "Lina", "Louis", "Lucia", "Luka", "Lydia", "Magnus", "Malik", "Marco", "Maria", "Marta",
    "Max", "Maya", "Mei", "Mila", "Miriam", "Nadia", "Naomi", "Nico", "Nina", "Noah", "Nora",
    "Olga", "Oliver", "Omar", "Oscar", "Paula", "Pedro", "Petra", "Priya", "Quinn", "Rafael",
    "Rania", "Ravi", "Rita", "Robin", "Rosa", "Ruth", "Samir", "Sara", "Sean", "Selma", "Simon",
    "Sofia", "Stefan", "Tara", "Theo", "Tina", "Tomas", "Uma", "Vera", "Victor", "Wendy", "Yara",
    "Yusuf", "Zara",
];

pub const LAST: &[&str] = &[
    "Abbott", "Adler", "Ahmed", "Allen", "Alvarez", "Andersen", "Archer", "Bailey", "Baker",
    "Banerjee", "Barnes", "Bauer", "Becker", "Bell", "Bennett", "Berg", "Bishop", "Blake", "Boyd",
    "Brandt", "Brooks", "Burke", "Carter", "Castillo", "Chan", "Chapman", "Clarke", "Cole",
    "Conrad", "Cooper", "Costa", "Cruz", "Dalton", "Davies", "Dawson", "Delgado", "Diaz", "Dixon",
    "Doyle", "Duarte", "Eklund", "Ellis", "Engel", "Farah", "Farrell", "Ferreira", "Fischer",
    "Fleming", "Flores", "Foster", "Fox", "Franklin", "Garcia", "Gibson", "Graham", "Grant",
    "Greene", "Gupta", "Haas", "Hale", "Hansen", "Harper", "Hayes", "Heller", "Holm", "Horvath",
    "Hughes", "Hunt", "Ibrahim", "Ito", "Jensen", "Kane", "Kaur", "Keller", "Khan", "Klein",
    "Kovac", "Kumar", "Lambert", "Larsen", "Lee", "Lindgren", "Lopez", "Lund", "Marsh", "Martin",
    "Mason", "Meyer", "Miller", "Mills", "Morales", "Moreno", "Murphy", "Nash", "Neumann",
    "Nguyen", "Nolan", "Novak", "Olsen", "Ortiz", "Osman", "Palmer", "Park", "Patel", "Pereira",
    "Perry", "Porter", "Price", "Quinn", "Ramos", "Reed", "Reyes", "Richter", "Rojas", "Romero",
    "Rossi", "Sato", "Schmidt", "Shah", "Silva", "Singh", "Sousa", "Stone", "Suzuki", "Tanaka",
    "Turner", "Vargas", "Vogel", "Wagner", "Walsh", "Warren", "Weber", "Wolf", "Wong", "Young",
    "Zhang", "Ziegler",
];

pub const STREETS: &[&str] = &[
    "Alder", "Amber", "Aspen", "Birch", "Bramble", "Bridge", "Brook", "Canal", "Cedar", "Chapel",
    "Cherry", "Clover", "Copper", "Cypress", "Elm", "Falcon", "Fern", "Forest", "Garden",
    "Granite", "Harbor", "Hazel", "Heron", "Hill", "Juniper", "Lake", "Laurel", "Linden", "Maple",
    "Meadow", "Mill", "Oak", "Orchard", "Pine", "Quarry", "River", "Rowan", "Station", "Sunset",
    "Willow",
];

pub const STREET_KINDS: &[&str] = &["Street", "Road", "Avenue", "Lane", "Way", "Court"];

pub const CITY_STARTS: &[&str] = &[
    "Alder", "Ash", "Bright", "Clear", "Cold", "East", "Elm", "Fair", "Fox", "Glen", "Gold",
    "Green", "High", "Kings", "Lake", "Long", "Maple", "Mill", "New", "North", "Oak", "Red",
    "River", "Silver", "South", "Stone", "Summer", "West", "White", "Winter",
];

pub const CITY_ENDS: &[&str] = &[
    "bridge", "brook", "bury", "dale", "field", "ford", "gate", "ham", "haven", "hill", "mouth",
    "port", "ton", "vale", "ville", "wood",
];

pub const COMPANY_WORDS: &[&str] = &[
    "Amber", "Anchor", "Apex", "Arrow", "Atlas", "Beacon", "Birch", "Blue", "Bright", "Canyon",
    "Cedar", "Cobalt", "Copper", "Coral", "Crown", "Delta", "Echo", "Ember", "Falcon", "Forge",
    "Garnet", "Granite", "Harbor", "Horizon", "Indigo", "Iron", "Juniper", "Lantern", "Lumen",
    "Maple", "Meridian", "Mosaic", "Nimbus", "North", "Onyx", "Orchard", "Pioneer", "Quartz",
    "Ridge", "River", "Sable", "Silver", "Solar", "Summit", "Tidal", "Timber", "Vector", "Willow",
];

pub const COMPANY_KINDS: &[&str] = &[
    "Analytics",
    "Builders",
    "Foods",
    "Freight",
    "Goods",
    "Group",
    "Health",
    "Holdings",
    "Labs",
    "Logistics",
    "Media",
    "Networks",
    "Partners",
    "Studios",
    "Supply",
    "Systems",
    "Tools",
    "Works",
];

pub const FILLER: &[&str] = &[
    "lorem",
    "ipsum",
    "dolor",
    "sit",
    "amet",
    "consectetur",
    "adipiscing",
    "elit",
    "sed",
    "do",
    "eiusmod",
    "tempor",
    "incididunt",
    "ut",
    "labore",
    "et",
    "dolore",
    "magna",
    "aliqua",
    "enim",
    "minim",
    "veniam",
    "quis",
    "nostrud",
    "ullamco",
    "laboris",
    "nisi",
    "aliquip",
    "commodo",
    "consequat",
];
