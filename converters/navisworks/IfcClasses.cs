using System.Text.RegularExpressions;
using NwcIO.Model;

namespace NavisworksToIfc;

static partial class IfcClasses
{
    public const string Site = "IFCSITE";
    public const string Building = "IFCBUILDING";
    public const string Storey = "IFCBUILDINGSTOREY";
    public const string Space = "IFCSPACE";
    public const string Proxy = "IFCBUILDINGELEMENTPROXY";

    // ifc4 classes by the number of attributes that follow Tag
    static readonly Dictionary<string, int> AttributesAfterTag = new[]
    {
        (0, "CIVILELEMENT DISTRIBUTIONELEMENT DISTRIBUTIONCONTROLELEMENT DISTRIBUTIONFLOWELEMENT ENERGYCONVERSIONDEVICE "
            + "FLOWCONTROLLER FLOWFITTING FLOWMOVINGDEVICE FLOWSEGMENT FLOWSTORAGEDEVICE FLOWTERMINAL FLOWTREATMENTDEVICE "
            + "FURNISHINGELEMENT GEOGRAPHICELEMENT"),
        (1, "ACTUATOR AIRTERMINAL AIRTERMINALBOX ALARM BEAM BOILER BUILDINGELEMENTPROXY BURNER CABLECARRIERFITTING "
            + "CABLECARRIERSEGMENT CABLEFITTING CABLESEGMENT CHILLER CHIMNEY COIL COLUMN COMPRESSOR CONDENSER CONTROLLER "
            + "COOLEDBEAM COOLINGTOWER COVERING CURTAINWALL DAMPER DISCRETEACCESSORY DISTRIBUTIONCHAMBERELEMENT DUCTFITTING DUCTSEGMENT DUCTSILENCER "
            + "ELECTRICAPPLIANCE ELECTRICDISTRIBUTIONBOARD FAN FASTENER FILTER FIRESUPPRESSIONTERMINAL FLOWINSTRUMENT "
            + "FLOWMETER FOOTING FURNITURE HEATEXCHANGER HUMIDIFIER INTERCEPTOR JUNCTIONBOX LAMP LIGHTFIXTURE MEDICALDEVICE "
            + "MEMBER OUTLET PIPEFITTING PIPESEGMENT PLATE PUMP RAILING RAMP RAMPFLIGHT ROOF SANITARYTERMINAL SENSOR "
            + "SHADINGDEVICE SLAB SPACEHEATER STACKTERMINAL STAIR SWITCHINGDEVICE SYSTEMFURNITUREELEMENT TANK "
            + "TRANSPORTELEMENT UNITARYEQUIPMENT VALVE WALL WASTETERMINAL"),
        (2, "ELEMENTASSEMBLY"),
        (3, "MECHANICALFASTENER"),
        (5, "DOOR STAIRFLIGHT WINDOW"),
    }.SelectMany(row => row.Item2.Split(' ').Select(name => (Name: "IFC" + name, Count: row.Item1)))
        .ToDictionary(row => row.Name, row => row.Count);

    static readonly Dictionary<string, string> ByRevitCategory = new()
    {
        ["Air Terminals"] = "IFCAIRTERMINAL",
        ["Cable Trays"] = "IFCCABLECARRIERSEGMENT",
        ["Casework"] = "IFCFURNITURE",
        ["Ceilings"] = "IFCCOVERING",
        ["Columns"] = "IFCCOLUMN",
        ["Conduits"] = "IFCCABLECARRIERSEGMENT",
        ["Curtain Panels"] = "IFCPLATE",
        ["Curtain Wall Mullions"] = "IFCMEMBER",
        ["Doors"] = "IFCDOOR",
        ["Duct Fittings"] = "IFCDUCTFITTING",
        ["Ducts"] = "IFCDUCTSEGMENT",
        ["Floors"] = "IFCSLAB",
        ["Furniture"] = "IFCFURNITURE",
        ["Lighting Fixtures"] = "IFCLIGHTFIXTURE",
        ["Pipe Fittings"] = "IFCPIPEFITTING",
        ["Pipes"] = "IFCPIPESEGMENT",
        ["Plumbing Fixtures"] = "IFCSANITARYTERMINAL",
        ["Railings"] = "IFCRAILING",
        ["Ramps"] = "IFCRAMP",
        ["Roofs"] = "IFCROOF",
        ["Rooms"] = Space,
        ["Stairs"] = "IFCSTAIR",
        ["Structural Columns"] = "IFCCOLUMN",
        ["Structural Foundations"] = "IFCFOOTING",
        ["Structural Framing"] = "IFCBEAM",
        ["Walls"] = "IFCWALL",
        ["Windows"] = "IFCWINDOW",
    };

    [GeneratedRegex("^IFC([A-Z]+)(TYPE|STYLE)$")]
    private static partial Regex TypeTab();

    [GeneratedRegex("^Pset_([A-Za-z]+)Common$")]
    private static partial Regex CommonPropertySet();

    public static bool IsSpatial(string ifcClass) => ifcClass is Site or Building or Storey or Space;

    public static string AttributesAfterTagOf(string ifcClass) =>
        string.Concat(Enumerable.Repeat(",$", AttributesAfterTag[ifcClass]));

    public static string OfRevitCategory(string category) => ByRevitCategory.GetValueOrDefault(category, Proxy);

    public static string OfIfcNode(NwcNode node)
    {
        // navisworks keeps the attributes of an ifc entity in a tab named IFC, but not its class
        var attributes = node.PropertyTabs.Where(tab => tab.Name == IfcModel.IfcAttributes).SelectMany(tab => tab.Properties)
            .Select(property => property.Name).ToHashSet();
        if (attributes.Contains("COMPOSITIONTYPE"))
        {
            return attributes switch
            {
                _ when attributes.Contains("REFLATITUDE") || attributes.Contains("REFELEVATION") => Site,
                _ when attributes.Contains("INTERIOROREXTERIORSPACE") => Space,
                _ when attributes.Contains("ELEVATION") => Storey,
                _ => Building,
            };
        }

        var names = node.PropertyTabs.Select(tab => tab.Name).ToList();
        return names.Select(name => TypeTab().Match(name))
            .Concat(names.Select(name => CommonPropertySet().Match(name)))
            .Where(match => match.Success)
            .Select(match => "IFC" + match.Groups[1].Value.ToUpperInvariant())
            .FirstOrDefault(AttributesAfterTag.ContainsKey, Proxy);
    }
}
